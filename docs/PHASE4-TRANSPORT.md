# Phase 4: the official mcpwarp layer under the engine

Design for moving the engine and the relay onto `ws-mixer-mcpwarp`
(`../ws-mixer-rust/ws-mixer-mcpwarp`, lib `ws_mixer_mcpwarp`, 0.1.1, not
tagged yet) and `ws-mixer` 0.2.0 (tag `ws-mixer-v0.2.0`), both from the
ws-mixer-rust checkout at `0edca88`. Read
[ARCHITECTURE.md](ARCHITECTURE.md) first. The integration guide is the
"For mcpwarp-desktop" section of the ws-mixer-rust README and "Several
services on one client" in the ws-mixer-mcpwarp README; the spec is
`MCPWARP.md` v0.6.2 with the v0.6.3 `disable` rule the crate implements.

Fixed and not reopened here: replace, don't wrap; one `Session` per server
on our one shared client; `serve_stream` with a `Host`-dispatching handler;
the engine's shape toward the Tauri layer stays as it is unless the spec
forces a change.

## 0. Module map

| Before | After |
|---|---|
| `crates/mcpwarp-proto`: envelope types, `register_batches` (≤ 100 per message), `decode`, name rule | **Removed.** `ws_mixer_mcpwarp::{encode_unregister, decode_envelope, InboundEnvelope, RegisterErrorCode, AppErrorCode, ServiceKind, is_valid_service_name}`. The name rule's user-facing reasons (`NameError`) move to `config.rs`, which asks `is_valid_service_name` first and only explains a refusal. |
| `engine/mod.rs`: hand-rolled register/unregister, batching, overload pause + outbox, transient retry (3 tries, then `Rejected`), stale-name unregister | `engine/mod.rs` drives one `session::Session` per server (`Svc`, `drive`, the timer list). Overload, transient backoff and the unregister wait are the session's. Stale-name unregister and the unregister-overtakes-register re-register stay in the engine. |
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
```

A server **wants a session** when it is enabled, not `Failed`, and not taken
over. Inputs, every one fanned out to all live and closing sessions in
config order, then each session's commands run to completion:

| Event | Engine | Sessions |
|---|---|---|
| `Connected(conn)` | `live += conn`, `current = conn` (unchanged) | create a session for every server that wants one and has none; `on_welcome(conn)` on each |
| `App(conn, body)` from a live conn | decodes once for engine-level ops: `error{UNSUPPORTED_VERSION}` closes the tunnel (hint unchanged; the sessions are dropped with the client), `error{CONNECTION_LIMIT}` sets the hint, a `registered` on `current` for a name with no live session and no closing one (whose own `unregister` releases it) is answered with `encode_unregister`, an `unregistered` for a server whose live session is registering or registered on `current` re-registers it with a fresh session (the edge may run them out of order) | `on_app(conn, body)` |
| `Drain(conn, reason)` | `replaced` on a live conn: connection take-over (§5); on a conn already gone: ignored | `on_drain(conn, reason)` (not for `replaced`) |
| `Disconnected(Some(conn))` | `live -= conn`; tunnel state as today (`classify_disconnect`, keyed by conn id) | `on_disconnected(conn)` on every session (a session created after the drain never knew `conn`; since 0.1.1 the session ignores it while another connection is live) |
| `Disconnected(None)` | as today | nothing (a dial that made no connection) |
| `Redial` | logged (`tracing::info`); it adds nothing the `Backoff` state lacks (`retry_in` is the same delay) | — |
| timer due | — | `on_timer(id)` on its session |

Ordering by conn id is the sessions' own (`live`, `draining`,
`superseded`); the engine keeps `live`/`current` only for the tunnel state
and for which connection a new session is welcomed on (`current`).

Commands → engine effects:

| Command | Effect |
|---|---|
| `SendApp{body, op}` | `client.send_app(body)`; a failure is `on_send_failed(op)` (a failed `register` waits for the next welcome) |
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

- **add / resume / re-add / fixed transport / Try again / out-of-order
  re-register**: all go through `start_session`, which creates the session
  and, on an already-live connection, feeds it `on_welcome(current)`
  itself (the host's job per the ws-mixer guidance); otherwise the next
  `Connected` does it.
- **pause / remove**: `session.close()` moves it to `closing` (it sends
  `unregister` only if it registered on the live connection, then waits
  for `unregistered` or 2 s). The route is disabled (pause) or removed.
- **retry one server** (Try again): for a `Rejected` server, taken over
  included: clears `taken_over`, then a fresh session welcomed on
  `current`, or `Pending` until the next welcome while disconnected.
- **retry every rejected server** (`retry_rejected`, run on window focus):
  skips taken-over servers, never takes a name back (§3.3 no ping-pong);
  a no-op while disconnected. `retry_on_focus` in the Tauri layer also
  ignores `TAKEN_OVER` when deciding whether to call it.
- **shutdown**: every live session is closed; the engine keeps reading
  events (refusing streams) until the closing set is empty, the last live
  connection ends, or `UNREGISTER_BUDGET` (2 s) runs out, then closes the
  client gracefully for at most `SHUTDOWN_CLOSE_BUDGET` (2.5 s; past it the
  close is dropped, which drops the event receiver and closes the client).
  `SHUTDOWN_BUDGET` = 4.5 s, under the app's 5 s `SHUTDOWN_TIMEOUT`
  (checked by a test).

Every `register`/`unregister` names one service (§2.1 "One service per
message"), so a Connected with N servers sends N messages. Batching is gone.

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
  `Event`s stay. Expectations change from one batched `register` to one
  message per server, in config order. New or rewritten:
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
4. Register on every `Connected` = `on_welcome` on every session; one
   service per `register`/`unregister` (the 100-per-message batch is gone).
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
8. `OVERLOADED` re-sends only the outstanding message of each session after
   1 s; there is no global send pause any more.
