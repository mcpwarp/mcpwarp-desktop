# Phase 4: the official mcpwarp layer under the engine

Design for moving the engine and the relay onto `ws-mixer-mcpwarp`
(`../ws-mixer-rust/ws-mixer-mcpwarp`, lib `ws_mixer_mcpwarp`, 0.1.1) and
`ws-mixer` 0.2.1, both from the ws-mixer-rust checkout at `1f66fe5` (tags ws-mixer-mcpwarp-v0.1.1, ws-mixer-v0.2.1, spec v0.8.0)
(`ws-mixer.ref`). Read [ARCHITECTURE.md](ARCHITECTURE.md) first. The
integration guide is the "For mcpwarp-desktop" section of the ws-mixer-rust
README and "Several services on one client" in the ws-mixer-mcpwarp README;
the spec is `MCPWARP.md` v0.7.2.

Fixed and not reopened here: replace, don't wrap; one `Session` per server
on our one shared client; `serve_stream` with a `Host`-dispatching handler;
the engine's shape toward the Tauri layer stays as it is unless the spec
forces a change.

## 0. Module map

| Before | After |
|---|---|
| `crates/mcpwarp-proto`: envelope types, `register_batches` (≤ 100 per message), `decode`, name rule | **Removed.** `ws_mixer_mcpwarp::{encode_unregister, decode_envelope, InboundEnvelope, RegisterErrorCode, AppErrorCode, ServiceKind, is_valid_service_name}`. The name rule's user-facing reasons (`NameError`) move to `config.rs`, which asks `is_valid_service_name` first and only explains a refusal. |
| `engine/mod.rs`: hand-rolled register/unregister, batching, overload pause + outbox, transient retry (3 tries, then `Rejected`), stale-name unregister | `engine/mod.rs` drives one `session::Session` per server (`Svc`, `drive`, the timer list); `engine/frames.rs` keeps their frames to one in flight per connection (§1.1). Overload, transient backoff and the unregister wait are the session's. Stale-name unregister stays in the engine. |
| `engine/transport.rs`: `hello.meta {client:"mcpwarp-desktop", version, os}` | `Identity::apply` on the `ClientBuilder`: `hello.meta {client:"sdk-rust", version:<crate>, os, integration}`, `hello.agent.runtime = "mcpwarp-desktop/<app version>"`, `X-Mcpwarp-Integration`, `User-Agent`, and the `drain{replaced}` redial veto. `INTEGRATION` is one constant UUID for the product. `AppSender` gains `close_immediate`. |
| `relay/{mod,body,chunked}.rs`: `httparse` head parser, framing, chunked decoder, hyper client, hop-by-hop rules, `/mcp` → target path mapping, other paths passed through | `relay/mod.rs`: `RouteTable` (unchanged idea), `Dispatch` (a tower `Service`, so a `bridge::Handler`) that picks the route by `Host`, a `Target` cache, and `Relay::serve(stream)` = `serve_stream(stream, &ctx, &dispatch)`. `body.rs`, `chunked.rs` and the `httparse` dependency are removed. |

## 1. Sessions on one connection

One client per engine run (as today). A session belongs to that client: it
is created on demand and dropped with the client (`stop`, kill switch,
`UNSUPPORTED_VERSION`, take-over close, client finished), so a fresh client
starts every server from scratch while the transient backoff counter still
carries across reconnects of the same client, as §3.2 asks.

```
Entry ── session: Option<Svc>        live registration (Svc = {id, Session})
Engine ─ closing: Vec<Svc>           sessions closing after pause/remove (unregister → wait → CloseGraceful)
       ─ timers: Vec<(svc id, TimerId, Instant)>   one wake-up in the select loop
       ─ frames: FrameQueue<Trigger>  the current connection's one frame in flight and who sends next
```

A server **wants a session** when it is enabled, not `Failed`, and not taken
over.

### 1.1 One frame in flight per connection

§2.6 Frames in flight and §3.2 One controller per connection: at most one
`register`/`unregister` is outstanding per connection, replies correlate by
frame order, and a host that multiplexes several controllers on one
connection serializes their frames and routes each reply to the controller
whose frame it answers. A `Session` assumes it is the
only controller on its connection: any `registered`, `unregistered` or
whole-frame `error` it is given answers its outstanding frame. So the engine
does both jobs, in `engine/frames.rs`:

```
FrameQueue ── conn: Option<ConnId>     the connection frames go out on (= current)
           ─ slot: Free | OnWire(sender) | Reserved(sender)
           ─ waiting: VecDeque<(sender, Trigger)>     FIFO
sender  = Session(svc id) | Engine
Trigger = Welcome | Retry(TimerId) | Enable(conn, body) | Close | Release(name)
```

**Hold the trigger, not the frame.** A session marks its frame outstanding,
sets its sent-register flag and starts its 2 s close budget when it *emits*
`SendApp`, so the engine never delays an emitted frame. It delays the input
that makes a session send: `on_welcome`, a `RegisterRetry` timer firing, an
`enable` that names it, and `close()`. Those are queued per connection and
run (`pump`) only while the slot is free, head of the line first; a trigger
that sends nothing (a taken-over session's welcome, a close with nothing to
unregister) leaves the slot free and the next one runs. A trigger for a
session that cannot send (state `Connecting`, `Closing`, `Closed`: not
connected or ending) runs at once; a waiting `Close` also runs when the
line has no connection, so a closing session always gets its budget. Every
frame a session emits marks the slot `OnWire(it)`. The only frames emitted
outside a granted trigger are the answered session's own follow-up (its
queued register right after the reply, into the slot that reply freed) and
the `OVERLOADED` re-send, whose timer is run only while that session still
holds the reservation (a firing for a dropped line is discarded; the
session's queued welcome re-registers it).

**Routing.**

| Inbound op | Goes to |
|---|---|
| `registered`, `unregistered`, whole-frame `error` (any code but `CONNECTION_LIMIT` and `UNSUPPORTED_VERSION`) | only the slot's sender. `OnWire(Session)`: that session, and the slot is freed (`OVERLOADED`: kept `Reserved` for its re-send). `OnWire(Engine)`: taken by the engine, slot freed (`OVERLOADED`: kept `Reserved(Engine)`, see Stale names). `Reserved(Session)`: that session (nothing is on the wire, it decides), slot unchanged. `Reserved(Engine)`, `Free`: swallowed. |
| any reply on a connection other than the queue's (an old, drained one) | swallowed; the sessions ignore superseded connections anyway |
| `disable`, `conflict`, unknown ops, `error{CONNECTION_LIMIT}` | every session (they carry id/name; `CONNECTION_LIMIT` answers no frame, the edge's `4014` close follows) |
| `enable` | every session, except that the one it names (by name or server id) gets it as a queued trigger, since it re-registers |
| `error{UNSUPPORTED_VERSION}` | the engine: the tunnel closes fatally, every session and the queue are dropped with the client (the session would fail only the one whose frame it answered) |

**Orphan replies.** The slot is freed only by a reply to its frame, by that
connection's `Disconnected`, or by a replacement connection's welcome.
Never because the sender's local state changed: a take-over, a refusal, a
Try again that replaces the session or a close without `unregister` clear
the session's `outstanding`, but the edge still answers the frame on the
wire. That reply is swallowed (logged at debug) and frees the slot.

**Reservation.** After `OVERLOADED` the slot stays `Reserved(session)` while
that session's `Overload` timer is pending (§2.6: the slot stays reserved for the
re-send; nothing else goes out meanwhile). Only that session's own waiting
triggers may run during the pause (its `close` or `enable` folds into the
re-send). Once its re-send goes out the slot is `OnWire(it)` again; if the
re-send will not happen (settled, cancelled, closed, dropped) the
reservation ends after that session's commands run and the next trigger
goes.

**Connections.** The queue is keyed by connection: `send_app` goes to the
draining connection until the replacement is welcomed (that is where the
client sends). On every `Connected` the old line is dropped (its slot with
it) and every session gets a `Welcome` trigger in config order; a session
already ending gets `on_welcome` at once instead (it sends nothing, it only
learns the live connection). A `Close` still waiting there becomes
`abort()`: the new connection holds nothing for that name and the old
connection's end releases it. On `Disconnected` of the queue's connection
the slot and the line are dropped, every session sees `on_disconnected`,
then each `Close` that was waiting runs `close()`, which ends without a
frame (the session is no longer connected). A close requested while the
session still waits for its `Welcome` on this connection is an `abort()`
too (it never registered here).

**Stale names.** A `registered` on `current` that lists a name with no live
and no closing session is answered with an `unregister` from the engine
itself: a `Release(name)` trigger, sent in its turn (`OnWire(Engine)`).
`OVERLOADED` drops it like any frame: the slot stays `Reserved(Engine)`,
nothing in line runs meanwhile (another `Release` included), and the
engine re-sends that name itself after `min(1000 × 2^(n−1), 30000)` ms,
`n` counting consecutive `OVERLOADED` answers on this connection (reset
with the line). A dropped line drops the re-send too (the old connection's
end releases the name); a re-send that fails to go out frees the slot.

### 1.2 Inputs

Each input runs, then every held trigger the slot allows (`pump`):

| Event | Engine | Sessions |
|---|---|---|
| `Connected(conn)` | `live += conn`, `current = conn`; the queue moves to `conn` (§1.1) | create a session for every server that wants one and has none; a `Welcome` trigger for each, in config order |
| `App(conn, body)` from a live conn | decodes once for engine-level ops: `error{UNSUPPORTED_VERSION}` closes the tunnel (hint unchanged), `error{CONNECTION_LIMIT}` sets the hint, a stale `registered` name is released (§1.1) | routed per §1.1 |
| `Drain(conn, reason)` | `replaced` on a live conn: connection take-over (§5); on a conn already gone: ignored | `on_drain(conn, reason)` (not for `replaced`) |
| `Disconnected(Some(conn))` | `live -= conn`; tunnel state as today (`classify_disconnect`, keyed by conn id); the queue's own connection: line and slot dropped, the queue follows `current` | `on_disconnected(conn)` on every session (a session created after the drain never knew `conn`; since 0.1.1 the session ignores it while another connection is live); waiting closes then run |
| `Disconnected(None)` | as today | nothing (a dial that made no connection) |
| `Redial` | logged (`tracing::info`); it adds nothing the `Backoff` state lacks (`retry_in` is the same delay) | — |
| timer due | the engine re-sends its dropped `unregister` while the slot is still `Reserved(Engine)` | `on_timer(id)` on its session; a `RegisterRetry` of a session that can send is a queued trigger; an `Overload` runs only while that session holds the reservation |

Ordering by conn id is the sessions' own (`live`, `draining`,
`superseded`); the engine keeps `live`/`current` for the tunnel state and
for which connection the queue sends on.

Commands → engine effects:

| Command | Effect |
|---|---|
| `SendApp{body, op}` | `client.send_app(body)`, slot `OnWire(session)`; a failure is `on_send_failed(op)` and holds no slot (a failed `register` waits for the next welcome, a failed `unregister` ends the close wait) |
| `StartTimer` / `CancelTimer` | `timers` |
| `Emit(Registered(reg))` | `Active{id, url}`, route set for `reg.url`'s host, "Online at …" |
| `Emit(State(Connecting\|Registering))` | `Active` → `Pending` (`DisabledRemote` waits for the register reply) |
| `Emit(Disabled{reason})` | `DisabledRemote{reason}` (`"disabled"`, the spec default, reads as no reason), route disabled. A `disable` that arrives before `registered` is held by the session and emitted right after `Registered` only for the server whose id it names (0.1.1, v0.6.3 rule); the engine has no logic of its own for it |
| `Emit(Enabled)` | `Pending`, "Enabled on the dashboard" |
| `Emit(Retry{info})` | `Pending`, "Could not go online (…); retrying in N s" |
| `Emit(Error{RegisterRefusal})` | refused after an earlier registration: `Rejected{code}`, session dropped, route removed |
| `Emit(Error{..})` other | traced |
| `Fatal(err)` with a register code | `Rejected{code, message}`, session dropped, route removed (per service; the connection stays) |
| `Fatal(err)` with `UNSUPPORTED_VERSION` | already handled at engine level |
| `CloseImmediate` from a `conflict` op | per service: `Rejected{code:"TAKEN_OVER"}`, sticky (`taken_over`), session dropped, route kept but marked `taken_over` (its streams are reset, §2) until it registers again or is removed; the connection stays open for the others |
| `CloseGraceful` | the closing session is dropped |

Per-server commands:

- **add / resume / re-add / fixed transport / Try again**: all go through
  `start_session`, which creates the session
  and, on an already-live connection, queues its `Welcome` trigger (the
  host's job per the ws-mixer guidance): it registers once the frame ahead
  of it is answered. Otherwise the next `Connected` does it.
- **pause / remove**: the session moves to `closing` and its `Close` is
  queued (run at once if it cannot send, an `abort()` if its welcome was
  still waiting). `close()` sends `unregister` only if it registered on the
  live connection, then waits for `unregistered` or 2 s. A pause while the
  session's own `register` is on the wire waits for that reply first. The
  route is disabled (pause) or removed at once.
- **retry one server** (Try again): for a `Rejected` server, taken over
  included: clears `taken_over`, then a fresh session welcomed on
  `current`, or `Pending` until the next welcome while disconnected.
- **retry every rejected server** (`retry_rejected`, run on window focus):
  skips taken-over servers, never takes a name back (§3.3 no ping-pong);
  a no-op while disconnected. `retry_on_focus` in the Tauri layer also
  ignores `TAKEN_OVER` when deciding whether to call it.
- **shutdown**: every live session is closed; the engine keeps reading
  events (refusing streams, routing replies) until the closing set is
  empty, the last live connection ends, or `UNREGISTER_BUDGET` (2 s) runs
  out, then closes the client gracefully for at most
  `SHUTDOWN_CLOSE_BUDGET` (2.5 s; past it the close is dropped, which drops
  the event receiver and closes the client). `SHUTDOWN_BUDGET` = 4.5 s,
  under the app's 5 s `SHUTDOWN_TIMEOUT` (checked by a test). The
  `unregister`s are serialized like every other frame: N registered servers
  are N round trips inside the one 2 s budget. They go out in turn; when the
  budget ends, the one in flight stays unconfirmed and the rest are never
  sent, and the client close releases their names on the edge (the edge
  keeps no registration past the connection). The budgets are not raised
  for large N.

Every `register`/`unregister` names one service (§2.1 "One service per
message"), so a Connected with N servers sends N messages, one at a time.
Batching (the multi-service profile) is not used.

## 2. The handler

`Relay::serve(stream)` builds nothing per call except the future:
`serve_stream(stream, &self.ctx, &self.dispatch)`. The SDK does the HTTP:
head limits, `/mcp` only (anything else `404 {"error":"not_found"}`), body
buffered up to 4 MiB (`413` above), response framing (SSE chunk by chunk),
peer reset aborts the handler.

`ctx = ServeContext::new(|| ServeState::new(Registered).conflict(taken_over))
.state_for_request(request_state)`. The `new` closure is read when the
stream arrives and carries the connection-wide fact: `conflict` after a
connection take-over (every later stream is reset `CANCEL`).
`request_state` runs once per request after the head, before the path
check and before any body byte. It keys the route by `RequestInfo::host()`
(port dropped, lowercase, trailing dot dropped, as `Dispatch` keys it):

| Route | State | SDK answer |
|---|---|---|
| `taken_over` (this server's name went to another connection, §3.3) | `Registered`, `conflict(true)` | RESET `CANCEL` "service taken over by another connection", on any path, body unread |
| `off: Some(Paused \| Dashboard)` | `Disabled` | `/mcp`: `503 {"error":"service disabled"}`, body discarded unread; logged here as `POST /mcp → 503 server is paused` / `disabled on the dashboard`. Other paths: `404` |
| none, or anything else | `Registered` | on to `Dispatch` (`404` for other paths, `413` over the cap) |

There is no `RegistrationState` for "no such service" (the README's
sketch returns `Unavailable`, a `503`, for an unknown host); an unknown host
stays `Registered` here so that it keeps its `404` from `Dispatch`.

`Dispatch::call(req)`: `host = req.uri().host()` (lowercase, trailing dot
dropped) → `RouteTable::get(host)`:

| Route | Response |
|---|---|
| none, or `taken_over` | `404 {"error":"not_found"}` |
| `off: Some(..)` | `503 {"error":"service disabled"}` as an app response: only reached when the route was turned off while the body was read |
| `down: Some{reason, retry_after}` | `503`, `Retry-After: N`, `text/plain` `"<reason>\n"`: the existing fixed public reasons ("The server is starting." …); never touches the port |
| `target: None` | `502 {"error":"local server unreachable"}` |
| otherwise | the cached `Target` for (server name, local URL): `target.clone().call(req)`; its untouched `502`/`504` are written byte-exact by the SDK |

Resulting precedence (§4.4): connection take-over RESET (row 0); bad head
(row 1); taken-over host RESET; other path `404` (row 2); paused/disabled
`503` (row 3); body over 4 MiB `413` (row 4); then `Dispatch`: unknown host
`404`, down `503` + `Retry-After`, no target `502`, the local server. The
last group is app responses, so their body is read (up to the cap) first:
an unknown host or a down server sent more than 4 MiB gets `413`. The down
`503` stays an app response because the SDK's own `503` has no
`Retry-After`.

Every answer is logged on the server's log book as before:
`POST /mcp → 200 (12 ms)`, `→ 503 The server is starting.`; a `502`/`504`
that `bridge::target_reply` marks as the `Target`'s own adds "local server
is unreachable" / "local server did not answer in time".

**Target cache**: `Mutex<HashMap<name, (Url, Target)>>`. A lookup with the
same URL clones the cached `Target` (shared hyper pool); a different URL
(child restart on a new port, web server path found, transport change)
builds a new one and replaces it; `forget(name)` on remove. The URL is
`Entry::local_target()` as today: the config URL for HTTP servers, the
bridge URL for stdio children, the child's own address for web server
children. `Target` timeout: 30 s for response headers (it covers connect;
the separate 5 s connect timeout is gone).

## 3. Path token and public URLs

The only random path token in this app is the stdio bridge's loopback path
(`http://127.0.0.1:<port>/<128-bit hex>/mcp`). It never was in a public URL
and it stays: it keeps other local processes from guessing the bridge, and
the `Target` URL simply includes it (`/mcp` maps onto the target's whole
path). Public URLs are, as before, `registered.services[].url`, displayed
as sent. What changes publicly: only `/mcp` is served. A public path other
than `/mcp` used to pass through to the local server; it is now `404`
(§4.3). `Host` is the routing key and the security boundary.

## 4. Kill switch

Unchanged in effect: `relays.abort_all()` drops every `serve_stream`
future, which drops the handler call (closing the local connection) and
resets the stream `CANCEL`; then the client is closed with
`close_with("CLIENT_STOPPED: traffic stopped by the user")` and the
sessions are dropped without `unregister`. Keep-awake and signed-in logic
are untouched.

## 5. Take-over

- **`conflict` op for one name**: that server only (row above). It shows
  as `Rejected` with code `TAKEN_OVER` ("Taken over by another copy of
  mcpwarp", the same words as the connection hint, since the other copy
  may run on this computer too), with Try again. Nothing re-registers it,
  not a reconnect and not the retry-on-focus of rejected servers, until
  the user presses its Try again, resumes it or re-adds it (§3.3: no
  ping-pong; restarting is a human decision). Try again while offline
  queues it for the next welcome.
- **`drain{replaced}`** on a live connection: the whole connection was
  taken over. `Identity::apply` already vetoed the replacement dial; the
  engine sets the connection conflict flag (streams reset), closes with
  `close_immediate(TAKEN_OVER_MESSAGE)`, drops every session, and shows
  `Closed{fatal:false, hint:Error{"Another copy of mcpwarp on your account
  took over. …"}}`, so the status bar offers Reconnect.

## 6. Status text

`describe_status` was evaluated for the status bar and not adopted. It
describes the single-service `TunnelStatus` (`off`/`connecting`/`online`/
`disabled`/`conflict`/`error`), which this engine never produces, and its
English strings leak terms we keep off the screen ("Plugin update
required", "Access token was rejected", "Another instance took over this
name"). `words.ts` keeps the status bar's existing words (Stopped by you,
Reconnecting in N s, Too many devices…).

## 7. Tests

- **Engine** (`engine/tests.rs`): the existing fake connector and synthetic
  `Event`s stay. One message per server, in config order, one at a time:
  the fake edge answers each frame before the next goes out
  (`answer_registers`, `register_live`). The frame queue
  (`sessions_on_one_connection_take_turns`,
  `a_server_added_while_live_waits_for_the_slot`,
  `a_reply_for_an_ended_session_frees_the_slot`,
  `a_disconnect_clears_the_line`, `a_replacement_welcome_drops_the_old_line`,
  `overloaded_answers_only_the_frame_on_the_wire`,
  `a_whole_frame_error_settles_only_the_frame_on_the_wire`,
  `unsupported_version_ends_every_session`,
  `a_resume_waits_for_the_pause_to_be_confirmed`,
  `shutdown_unregisters_one_at_a_time_within_its_budget`,
  `an_overloaded_re_send_does_not_cross_a_replacement`,
  `an_overloaded_stale_release_is_re_sent`,
  `a_reply_during_an_overloaded_pause_settles_it`,
  `a_close_folds_into_a_reserved_slot`), plus
  `FrameQueue`'s own unit tests in `engine/frames.rs`. New or rewritten:
  `transient_rejections_back_off_and_never_stick`,
  `overloaded_resends_only_the_outstanding_message`,
  `a_conflict_takes_one_server_over_and_keeps_the_others`,
  `a_replaced_drain_takes_the_connection_over`,
  `a_refusal_after_registering_ends_that_server_only`,
  `shutdown_waits_for_unregistered_then_closes`,
  `shutdown_gives_up_waiting_after_the_unregister_budget`,
  `shutdown_waits_for_a_slow_close_within_its_budget`,
  `unknown_codes_are_refusals`,
  `redials_are_consumed_without_changing_the_state`,
  `try_again_on_a_taken_over_server_while_offline_waits_for_the_welcome`,
  `every_session_made_while_connected_registers_at_once`,
  `a_session_made_during_a_drain_ignores_the_old_connections_end` (since
  0.1.1 on the session's own rule, with no engine-side filter),
  `a_disable_before_registered_disables_only_the_server_it_names`,
  `identity_is_the_sdks_with_the_product_integration`; the conflict test
  also checks that `retry_rejected` leaves a taken-over server alone and
  that its route stays marked `taken_over` until it registers again.
  Tauri: `the_engine_shutdown_fits_the_quit_bound`.
- **Relay** (`relay/tests.rs`), on `Stream::new_in_memory` (ws-mixer
  `test-util`) against a hyper upstream: host dispatch to two servers,
  unknown host `404` (prefix, suffix and subdomain lookalikes too), other
  paths `404` without reaching the target,
  disabled `503`, and before an oversized body (not `413`), a taken-over
  host reset on any path while the others are served, down `503` +
  `Retry-After` never connecting, SSE arriving
  incrementally, a peer reset while waiting and while streaming closes the
  upstream connection, the `Target` cache reused for one URL and replaced
  for a new one, unreachable `502` byte-exact, slow headers `504`, the
  head deadline reset, every stream reset after a connection take-over.
- The process-backed engine tests (bridge, web server route following,
  503 while starting) run unchanged apart from the message shape.
- `config.rs`: the name rule's reasons agree with `is_valid_service_name`
  (`name_reasons_follow_the_sdk_rule`).
- UI: `words.test.ts` covers the `TAKEN_OVER` row words.

## 8. ARCHITECTURE.md contract changes

1. Stack: `ws-mixer-mcpwarp` path dependency next to `ws-mixer`; both
   from the one checkout pinned in `ws-mixer.ref`.
2. Layout: `crates/mcpwarp-proto` removed.
3. `hello.meta` is the SDK's `{client:"sdk-rust", version, os,
   integration}`; product identity is `integration` (one constant UUID) and
   `hello.agent.runtime = "mcpwarp-desktop/<version>"`.
4. Register on every `Connected` = `on_welcome` on every session, in
   config order, one frame in flight per connection (§1.1); one service
   per `register`/`unregister` (the 100-per-message batch is gone).
5. Transient register codes retry forever with `1 s … 30 s` backoff and
   never become `Rejected`; unknown codes are refusals (`Rejected`), not
   transient.
6. New rejection code `TAKEN_OVER` (per-service `conflict`), sticky until
   that server's own Try again / resume / re-add (`server_retry` on it
   works while offline too; the retry of all rejected servers on window
   focus skips it); `drain{replaced}` closes the tunnel
   (`Closed`, not fatal, with a hint) instead of redialing.
7. Request path: the SDK's bridge. Only `/mcp` is served (other paths
   `404`, no pass-through); request bodies are buffered, 4 MiB cap (`413`);
   taken-over host RESET `CANCEL` and disabled/paused `503
   {"error":"service disabled"}`, both decided per `Host` before the body
   (`state_for_request`); unknown host `404 {"error":"not_found"}`, down
   `503` + `Retry-After` (text unchanged), no target `502`, all three after
   the body (§2 has the full order); the `Target` adds `x-forwarded-host` /
   `x-forwarded-proto` and appends the inbound query after the target's
   own (it used to merge, inbound winning). 30 s for response headers,
   no separate connect timeout; the head is the SDK's (64 KiB, 10 s,
   RESET instead of our `408`).
8. `OVERLOADED` answers the one frame in flight: its session re-sends it
   after `1 s, 2 s … 30 s`, and the connection's slot stays reserved for
   that re-send, so no other frame goes out during the pause.
