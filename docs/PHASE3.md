# Phase 3: "From a package" servers

Design for running MCP servers from npm and PyPI on the user's computer and
giving them a public URL through the existing tunnel. Read
[ARCHITECTURE.md](ARCHITECTURE.md) first. This doc supersedes the
`Target::Stdio` line in its "Local model" section.

Fixed and not reopened here: Rust core, no sidecar for our own logic, Node 24
LTS and uv bundled in the app (not downloaded at first run), Svelte 5 runes,
macOS first, Windows/Linux must compile, non-technical users, plain words.

## 0. What changes, in one picture

```
public client ──tunnel──> relay (unchanged) ──HTTP──> stdio-bridge 127.0.0.1:<port>/<token>/mcp
                                                          │  JSON-RPC over stdin/stdout
                                                          ▼
                                            child process (node … / uv tool exe)
                                                          │  stderr
                                                          ▼
                                                    LogBook (existing)
```

- New crate `crates/stdio-bridge`: one child process exposed as a Streamable
  HTTP endpoint. No Tauri dependency, no mcpwarp-core dependency.
- New module `mcpwarp-core::processes`: the `ProcessManager` (supervisor,
  restart policy, package installs). Lives next to `LogBook`, outside the
  engine, so a runtime restart (endpoint change) does not restart children.
- The relay is unchanged. The engine sets `Route.target` to the bridge URL
  instead of `Target::http_url()` for stdio/package servers.
- Tauri layer: resolves bundled runtime paths, passes them into core, new
  commands and one new event.

### Spec input that shapes the bridge

MCP revision **2026-07-28** (current) removed protocol sessions, the GET
stream, SSE resumability and the `initialize` handshake from Streamable HTTP;
every request carries its version in `_meta`, server-to-client requests
moved inside results (MRTR), and server notifications moved to
`subscriptions/listen` (a POST whose SSE response stays open). Revisions **2025-03-26 … 2025-11-25** have
`Mcp-Session-Id`, GET SSE, server requests on SSE, and `initialize`.
Today's stdio servers (TS and Python SDKs) mostly speak the 2025 revisions;
public clients will be mixed for a while.

Decision: the bridge is a **transport bridge, not a protocol translator**.
It never rewrites a message of the child's except for JSON-RPC `id`s,
progress tokens and the subscription id
(`_meta["io.modelcontextprotocol/subscriptionId"]`) of messages for a
`subscriptions/listen`; the errors it sends itself are its own. On Automatic
it may write an `initialize` of its own to find out the child's version
(below), and, if that shows nothing, a second one and a `server/discover`.

**One MCP version per server process, v1 if the server speaks both.** A
dual-era client can fall back to v1 and a 2025-only client cannot move up, and
SDK servers that speak both lock to one version on their first requests. So
the first line a child receives is an `initialize`, and its answer decides
which version the process is served as, for the life of the process. Nothing is written before a client comes,
and until then the version is unknown:

- A 2025 client comes first: its own `initialize` is forwarded unchanged.
- A 2026 client comes first: its request waits while the bridge sends its
  own `initialize`, asking for 2025-11-25 with that client's name, version and
  capabilities. If the child rejects it without naming its versions, the
  bridge asks again in its own name, then with `server/discover`, each at most
  once per process. A child that has not shown its version 15 s after the 2026
  client came is served as MCP v1 until it does.

The two versions:

- **MCP v2** (protocol 2026-07-28): the bridge serves 2026 clients
  (stateless, a version in `_meta` of every request, `subscriptions/listen`)
  and passes their requests through once the headers and `_meta` check out.
  Every 2025-shaped request is refused by the bridge and never forwarded: an
  `initialize` with 400 and -32022, any other POST with 400 and -32600, GET
  and DELETE with 405, each naming the 2026 versions the child listed.
- **MCP v1** (protocol 2025-11-25 and earlier): the bridge serves 2025
  clients (`initialize`, sessions, GET stream, DELETE) as an HTTP server of
  that era. A 2026 request gets a 400 that is not a modern error, so a
  dual-era client falls back to `initialize` as it would against that server
  directly.

**The MCP version setting.** A stdio server (package or custom command) has
an "MCP version" setting, `Automatic` (the default), `v1` or `v2`, saved as
`"mcp_version": "auto" | "v1" | "v2"` on its target (left out when `auto`).
It changes only who decides; still one process, one version, no re-probing:

- **Automatic:** the child's answer decides, as above.
- **v1:** the bridge asks nothing; the process is MCP v1 from the start. A
  child that rejects `initialize` naming only 2026 versions does not flip
  the process: the client gets the rejection as it is, the server's status
  says it does not speak MCP v1 (§6, Server row), and that is noted once per
  process.
- **v2:** the bridge asks nothing here either; the process is MCP v2 (protocol
  2026-07-28) from the start, and refusals name `["2026-07-28"]`. A child
  that answers a forwarded client `server/discover` with anything but a
  modern answer is noted once per process, and from then on no 2025 client
  refused there is noted; its errors reach the clients as they are.

Changing the setting restarts the server's process; the version never
changes inside a running one.

The trade-off, accepted: on Automatic a dual-era server is served as MCP v1
whatever order clients arrive in, so dual-era clients fall back to 2025 on it
and a client fixed to 2026 cannot use it; that client needs the server set to
v2, which then refuses 2025-only clients. A 2025-only client still cannot use
a 2026-only server. A restart asks again, so on Automatic the version can
differ from the last run only if the server took longer than the probe
timeout to answer in one of them; setting the version takes that away.

## 1. `crates/stdio-bridge`

### Layers

| Layer | Type | Job |
|---|---|---|
| Pipe | `Bridge::new(rd: impl AsyncRead, wr: impl AsyncWrite, cfg)` | JSON-RPC framing, id mapping, sessions, HTTP endpoint. Knows nothing about processes. Writes nothing before a client comes; a failed write to the child's stdin closes the bridge. |
| Process | `ChildProcess::spawn(LaunchSpec)` | Spawn with a process group / job object, stdin/stdout/stderr pipes, graceful stop, exit status. |
| Glue | `StdioServer::start(LaunchSpec, cfg) -> StdioServerHandle` | Pipe + Process + listener; emits `BridgeEvent`s (`Spawned{pid}`, `Exited{code, signal, uptime}`, `Stderr(line)`, `StdoutNoise(line)`, `ServerLog(line)`, `Note(text)`, `McpVersion(v)`). |

The pipe layer over an arbitrary byte pair lets core tests run the bridge
against an in-process fake server over `tokio::io::duplex`, with no
processes.

### HTTP endpoint

- `hyper` 1.x server (`http1` + `server` features; already in the workspace
  as dev-deps of core), bound to `127.0.0.1:0`. One listener per enabled
  server; the port lives as long as the server stays enabled (child restarts
  keep the port, so the route never goes stale). Pause closes it; Resume
  binds a new port and the engine updates the route.
- Path is `/<token>/mcp`, `token` = 128-bit random hex minted per listener.
  The relay maps the public `/mcp` to the target path, so the token is
  invisible to public clients. Any other path → 404.
- `Host` must equal `127.0.0.1:<port>` exactly (the relay already rewrites
  `Host` to the target authority). Anything else → 403. Together with the
  token this blocks DNS rebinding and other local processes or users finding
  the endpoint.
- `Origin` is deliberately not checked, although 2025-11-25 says servers
  MUST: the only caller is the relay, which forwards the public client's
  `Origin` (browser clients send their own), so any allow-list would be
  arbitrary, and the attack the rule exists for (DNS rebinding) is already
  blocked by the loopback bind, the exact `Host` match and the token.
- POST body cap 16 MiB → 413. `Content-Type` other than `application/json`
  → 415. JSON arrays (batches, dropped in 2025-06-18) → 400 with a JSON-RPC
  error.

### Session model

**One child process, shared by all public clients.** Rejected: one process
per session (stateless 2026 clients have no session to key on, every new
conversation would pay a cold start and RAM, and N copies of a browser or
database server is surprising).

Two texts below carry a parenthesis that follows the versions the child
listed: one version reads `MCP v2 (protocol 2026-07-28)`, several read
`MCP v2 (protocols 2026-07-28, 2027-01-15)`.

| Situation | Bridge does |
|---|---|
| Bridge made, set to v1 or v2 (`BridgeConfig::mcp_version`) | Writes nothing and arms no deadline, now or later: the verdict is the setting's (v2: `supported` is `["2026-07-28"]`), reported at once as `BridgeEvent::McpVersion`. Every rule below for MCP v1 or MCP v2 applies from the start; a child response carrying the probe's id is not a probe answer (none was sent) and is dropped like any unknown id. |
| Bridge made on Automatic (the child has just been spawned) | Writes nothing and reports no version until a client comes. At any time a write to the child's stdin that fails closes the bridge: waiters get 503, and `StdioServer` stops the child and the supervisor restarts it with backoff. No verdict is taken from a child that cannot be written to. |
| No verdict, a 2025 `initialize` comes | Forwarded as on MCP v1 (below); at most one is in flight, and later ones wait for its reply. |
| No verdict, a 2026 request or notification comes | It waits. If no `initialize` is in flight the bridge writes its own: `protocolVersion` 2025-11-25, `clientInfo` and capabilities from the message's `_meta`, or `mcpwarp-stdio-bridge` and `{}`. That `_meta` is unchecked at this point, so only the client's name and version are taken (if both are non-empty strings of at most 256 bytes) and the capabilities that are objects. Either way a 15 s deadline starts (`DEFAULT_PROBE_TIMEOUT`, `BridgeConfig::probe_timeout`), the only one of the process: whatever the bridge asks next, it is not extended, so the answer stays within the relay's 30 s for a response head. An `initialize` that comes meanwhile joins the one in flight. The bridge never writes `notifications/initialized`; the first client's is forwarded. |
| The child answers the `initialize`, whoever's it is | **MCP v1:** a success naming a version before 2026-07-28 (or none); its result is cached as the handshake. Also a rejection whose `data.supported` names a date before 2026-07-28; nothing is cached then, and the next `initialize` is forwarded. **MCP v2:** a rejection whose `data.supported` names only `YYYY-MM-DD` dates of 2026-07-28 or later, or a success naming such a version; the verdict keeps those versions. After such a success every client waiting with an `initialize` gets the MCP v2 refusal below, not the child's reply, and no session. Any other rejection shows nothing; a client's is passed on. Unless a 2026 message has come, the version then stays unknown. If one has, the bridge asks its next question: the `initialize` above, one as `mcpwarp-stdio-bridge` with `{}` (left out if the first was already that), then `server/discover`, each at most once per process. Whoever waits is released once there is a verdict. |
| The child rejects the bridge's own `initialize` while clients wait behind it with theirs | Unless the rejection makes the child MCP v2, they don't get it: the first one's own `initialize` is forwarded, before the bridge asks anything else (a `server/discover` can lock a dual-era server to MCP v2), and the others, those with a provisional session included, wait for its reply as behind any client's. |
| The child answers the bridge's `server/discover` | **MCP v2:** a result whose `supportedVersions` lists at least one date of 2026-07-28 or later, or a -32022 error whose `data.supported` does; the verdict keeps only those versions. **MCP v1:** anything else, at once: -32601, -32602, -32603, -32600, -32020, -32021, a bare -32022, an empty or 2025-only list, any other error or result. Error codes sent as floats with an integer value (`-32601.0`) count as that integer. It is asked at most once per process. |
| No answer in 15 s | Served as MCP v1 for now ("silent"): a 2026 request is answered at once with the 400 below and never held. Nothing is cancelled, so the child can still answer: an `initialize` joins one still in flight, and is forwarded otherwise. A late answer settles the verdict by the rules above, with the "answered late" note if it is MCP v2. A late rejection that shows nothing has the bridge ask its next question, if one is left; no request is held for it. A late answer to `server/discover` counts even while an `initialize` is in flight, but if that one then succeeds, its version replaces it; an `initialize` that comes in between waits for that reply. A 2025 message that passed the check just before a silent child turned out to be MCP v2 may still reach the child, which answers it with its own error. |
| Waiting for the verdict | Nothing of a waiting 2026 message is written to the child before the verdict. A closed bridge gives 503. GET, DELETE and every 2025 POST but `initialize` do not wait: while there is no verdict they get the session rules below. |
| **MCP v1:** `initialize`, child not yet initialized | Forward it (id rewritten). Cache its result. Mint `Mcp-Session-Id` (128-bit random hex) on a successful response only. A rejected `initialize` is a 400 with the child's error and no session; it is not cached. |
| **MCP v1:** `initialize` rejected by the child | The rejection goes out as the child sent it (400, the client's id, no session). It is not cached: the next `initialize` is forwarded again. The bridge uses it for two things: to find out the version on Automatic (above), and for a child set to v1 whose rejection names only 2026-07-28-or-later versions in `data.supported`: no flip, but `BridgeEvent::McpVersion(NotV1)` and the note `This server is set to MCP v1, but it does not speak it: it accepts only MCP v2 (protocol 2026-07-28). Set its MCP version to Automatic in Settings.` (the versions the rejection names), once per process. |
| **MCP v1:** `initialize`, SSE form, no reply within 20 s | Commit 200 with a provisional session; it is removed if the reply turns out to be an error. The 20 s count from the request's arrival, so the wait for the verdict is part of them. |
| **MCP v1:** `initialize` carrying the 2026 request metadata | Refused after the verdict wait, not forwarded: 400, -32600 "An initialize request must not carry the 2026-07-28 request metadata.", because a stdio server that locks on the first message that makes a claim would take it for a 2026 client. The first one per client name (`params._meta` `clientInfo`) is noted, in one table of 16 (note kind, name) entries shared with the two refused-client notes below; once it is full, no new client is noted. |
| **MCP v1:** 2026 request | Not forwarded: 400, JSON-RPC -32600 "This server speaks MCP v1 (protocol 2025-11-25 and earlier) and does not accept MCP v2 requests." (not a modern error), so a dual-era client falls back to `initialize`. The first one per client name (`_meta` `clientInfo`, in the same table) is noted, also for a client that then falls back: `The client "Claude" sent an MCP v2 request and was refused: this server is served as MCP v1 (protocol 2025-11-25 and earlier). If the client cannot connect with v1 and the server supports v2, set its MCP version to v2 in Settings.` (`A client ...` without a name; without the last sentence on a server set to v1). |
| **MCP v1:** `notifications/initialized` from a 2nd+ session | Swallow, 202. |
| **MCP v1:** request with a known session id | Forward; touch the session. |
| **MCP v1:** request with an unknown session id | 404 (spec: client must re-initialize). |
| **MCP v1:** request without a session id (non-initialize) | 400 "missing session". |
| **MCP v1:** `DELETE` with a session id | Drop the session, 204. The child is untouched. |
| **MCP v1:** child exits | All sessions end. Next request with an old id → 404, so clients re-initialize against the new child, and the cache is rebuilt from the first new `initialize`. |
| **MCP v1:** session idle 30 min (no request, no GET stream) | Evicted (404 later). Cap 32 sessions; the least recently used is evicted beyond that. |
| **MCP v2:** 2025 `initialize` (plain or carrying the 2026 metadata) | Refused after the verdict wait, not forwarded: 400, `{"jsonrpc":"2.0","id":<client id>,"error":{"code":-32022,"message":"This server speaks MCP v2 (protocol 2026-07-28) and does not accept the older MCP v1 initialize handshake.","data":{"supported":[...],"requested":"<params.protocolVersion, or \"\" if it is not a string>"}}}`. The first one per client name (`params.clientInfo.name`, in the table of 16 (note kind, name) entries with the v1 note above) is noted: `The client "Claude" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28).` (`A client uses MCP v1 ...` without a name); on a server set to v2, once its child has answered a client `server/discover` as one that does not speak MCP v2 (below) the refusal is not noted. |
| **MCP v2, set to v2:** the child answers a forwarded client `server/discover` with a non-modern answer (by the probe's classifier) | The answer goes to the client as it is. The first time per process: the note `This server is set to MCP v2 (protocol 2026-07-28), but it does not speak it. Set its MCP version to Automatic in Settings.` No status. From then on a refused `initialize` (above) is not noted: the refused-client note would say the server speaks MCP v2. |
| **MCP v2:** any other 2025-shaped POST (request, notification, client response) | Not forwarded: 400, `{"jsonrpc":"2.0","id":<id>,"error":{"code":-32600,"message":"This server speaks MCP v2 (protocol 2026-07-28) and does not accept older MCP v1 requests.","data":{"supported":[...]}}}`; a notification gets the error object with no `id` member. Not noted. |
| **MCP v2:** `GET`, `DELETE` | 405, `Allow: POST`, `text/plain`: "This server speaks MCP v2 (protocol 2026-07-28), which has no sessions and no GET stream." Any other method: 405, `Allow: POST`, "Method not allowed." (`Allow: GET, POST, DELETE` on MCP v1 and while undecided). |
| **MCP v2:** no sessions, no GET stream | A child's notification with no subscription tag has nowhere to go and is dropped. |
| 2026 notification from a client (no `id`, a string protocol version in `_meta`) | Gated by the verdict like a 2026 request, but with no header or capabilities check and no in-flight slot: it waits for the verdict and is never written ahead of it; on MCP v1 it gets the same 400 as a 2026 request, with no `id` member, and nothing is written; on MCP v2 it is forwarded, 202; a closed bridge gives 503. A message carrying an explicit `"id": null` is an invalid request: 400 -32600 "Invalid Request" with `"id": null`, at once, whatever the verdict, and nothing is written. An enveloped `notifications/cancelled` or `notifications/initialized` is given 202 and not written once the verdict is MCP v2; on MCP v1 it gets the 400 above like any other 2026 notification. The first cannot name a stateless request and the second is of no use to a 2026 child. |
| **MCP v2:** request with `_meta["io.modelcontextprotocol/protocolVersion"]` (2026 stateless), whatever its `Mcp-Session-Id` | The session header is ignored. After the verdict and the header and `clientCapabilities` checks (below), forward as the anonymous session. |
| **MCP v2:** `subscriptions/listen` | Forwarded like any 2026 request, but only as SSE: `Accept` without `text/event-stream` → 406 with JSON-RPC -32600, not forwarded. At most 64 open (`max_listens`, 503 beyond), counted apart from the 256 in-flight requests, and counted once past the verdict (on insertion into the pending table, before the write to stdin completes), so one waiting for it holds no slot. Open until the client closes it, the child ends it, the stream overflows, or the child stops. |

Known limits, documented and accepted: the child sees the first client's
`clientInfo`/capabilities and negotiated version; later sessions get that
cached version. Servers that hold per-client state across sessions are rare
for stdio (they were built for one client). A request's final response is
dropped when earlier messages on its stream (progress, logs) are still unread
and adding it would pass the stream's byte budget (`post_budget`, 8 MiB by
default); the client then sees the stream end without a result. A response
larger than the whole budget still goes out when nothing is queued ahead of it.
When a 2026 client comes first on Automatic, the `initialize` the child sees is
the bridge's, with that client's identity and capabilities, and later clients
get the 2025-11-25 it negotiated, also on a server that speaks only v1. If that
first client is fixed to 2026 it is refused on MCP v1, and the server stays
initialized as it. Such a client needs the v2 setting on a dual-era server. A
2026-only server that hangs on `initialize` instead of rejecting it is served
as MCP v1 after 15 s; the v2 setting fixes it. 2025-only clients are refused by
2026-only servers.
After a silent child turns out to be MCP v2, the 2025 requests already
forwarded to it keep running and get their answers, but nobody can cancel them
or answer a server request sent on their streams; they end when the child
answers, their stream closes, or the child stops (they then get the stopped
error, as under Process death).

### Correlation and routing

- **Client → child requests:** the bridge replaces `id` with its own `u64`
  (monotonic) and keeps `bridge_id → (session, original id, sink)`. The
  child's response is looked up by `bridge_id`, its `id` restored, and it is
  written to that request's sink. An unknown id from the child → log, drop.
- **Progress tokens:** `params._meta.progressToken` is rewritten to
  `b<bridge_id>` and mapped back on `notifications/progress`, since two
  sessions can pick the same token.
- **Child → client notifications:** `notifications/progress` and
  `notifications/cancelled` go to the session owning the request.
  `notifications/message` (logging) goes to all sessions and is also copied
  to the log book. `*/list_changed` and `resources/updated` without a
  subscription id go to all sessions' GET streams.
- **Subscriptions (2026):** the child tags its messages for a listen with the
  bridge id in `_meta["io.modelcontextprotocol/subscriptionId"]`. The bridge
  rewrites it to the client's id and delivers the message on that listen's
  stream only: the acknowledgement, every notification, and the final response
  (whose `id` and `result._meta` tag are both the client's). A tagged
  notification for no open listen is dropped; tagged messages never reach a
  GET stream and untagged ones never reach a listen, except a
  `notifications/progress` carrying the listen's own progress token. Bridge
  ids start at 2^30 (still a valid `i32` request id for older SDKs), so a child's `notifications/cancelled` for one of its own
  small request ids cannot be taken for a listen.
- **Child → client requests** (sampling, elicitation, roots/list): `id`
  rewritten into a second map. Routed to the POST SSE stream of the one
  in-flight request if exactly one session has requests in flight, else to
  the most recently active session's GET stream. If there's nowhere to send
  it, the bridge answers the child with JSON-RPC error `-32603` "no client
  connected". `ping` from the child is answered by the bridge itself.
- **Client → child responses** (POST body is a JSON-RPC response): mapped
  back to the child's id, written to stdin, 202.

### Response mode

Requests are answered with `200 text/event-stream` as soon as the message is
written to stdin; the final response ends the stream. Clients must support
SSE, and SSE-always means (a) progress and server requests can interleave,
(b) the relay's 30 s response-header timeout never fires on slow tools. If
the client's `Accept` lacks `text/event-stream`, the bridge waits and answers
`application/json`. Notifications and responses from clients → 202 (a 2026
notification may instead get the verdict's 400 or 503, above, and on an
MCP v2 process a 2025 one gets its 400).

SSE events are `event: message\ndata: <compact json>\n\n`. A `: ping`
comment goes out every 15 s on idle streams (public proxies drop idle
connections at ~100 s). No event ids and no `Last-Event-ID` resumption
(optional in 2025, removed in 2026).

2026 requests hold the SSE head for up to 2 s for the child's first message,
so that the errors a 2026 HTTP server reports by status get it: -32020,
-32021 and -32022 are 400, -32601 is 404; every other error, -32602
included, stays inside the 200. A later error stays inside the 200 as well.
The JSON form always waits for the final response and maps it. `initialize`
holds up to 20 s (SSE form, counted from the request's arrival) for the same
reason: a rejection is a 400 without a session. If the child has not replied
by then, the head goes out as 200 with a provisional session, removed if the
reply is an error and ended with an error event if the child stops first.

A listen keeps the 2 s hold: its first message is normally the
acknowledgement, which commits the 200 at once, and a child without
`subscriptions/listen` answers -32601, a 404. Once the head is out no timer
of the bridge ends a listen; the 15 s ping keeps it alive. Counted from the
request's arrival, the head goes out after at most the probe timeout (15 s,
if the child has no verdict yet, however many questions the bridge asks) plus
the 2 s hold, unless the child has stopped reading its stdin (the write waits
for room, as for any request).

On a 2026 request to an MCP v2 child the bridge validates
`MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name` against the body (400
-32020, not forwarded; `Mcp-Name` only for `tools/call`, `prompts/get` and
`resources/read`, base64 form `=?base64?...?=` decoded) and answers a
missing `clientCapabilities` in `_meta` with 400 -32602 itself. A request to
an MCP v1 child gets the 400 -32600 refusal whatever its headers. The headers
never reach the child (stdio has none) and `Mcp-Param-*` is ignored.

### Cancellation

- Client sends `notifications/cancelled` (2025): `requestId` rewritten,
  forwarded, pending entry dropped, the SSE stream ended.
- Client drops the POST SSE stream: for a 2026 request (version in `_meta`),
  that is the cancellation signal by spec, so the bridge sends
  `notifications/cancelled` to the child, with the 2026 envelope (`_meta`
  with the protocol version, empty capabilities and the bridge's
  `clientInfo`). For a 2025 session, disconnect is not a cancellation by
  spec: the request keeps running and its response is discarded.
- Client closes a listen stream: the same enveloped `notifications/cancelled`
  to the child with the listen's bridge id, as for any 2026 request; the
  same goes when the bridge cuts a stream itself (byte budget).
- A forwarded `server/discover` is never cancelled: the bridge lets it
  finish and drops the answer.
- An `initialize` is never cancelled, not when its client leaves and not
  on a client's `notifications/cancelled` naming it, so the child's answer,
  when it comes, settles the handshake state.
- The cancellation of a 2025 request is the client's own, forwarded without
  an envelope. The bridge's own cancellations are only ever of 2026
  requests, which exist only on an MCP v2 process, and always carry the
  envelope.
- The child ends a listen with a result (relayed with the client's ids, the
  stream ends) or, as stdio servers do, with `notifications/cancelled` naming
  the listen (not relayed; the stream just ends). If the child sends its
  cancel before its result, the listener sees the stream end without the
  result; result first, then cancel, delivers the result.

### Framing, size limits, backpressure

- stdout: newline-delimited JSON, `\r` trimmed, line cap 16 MiB. An oversize
  line is discarded up to the next newline and logged ("message too large").
  Non-JSON lines (servers that print banners to stdout, a common bug) are
  logged as `(stdout) …` and ignored, not fatal. A top-level array from the
  child is split into messages.
- stdin: `serde_json::to_vec` (escapes newlines) + `\n`, written by one
  writer task fed by a bounded channel (64). POST handlers await capacity, so
  a slow child pushes back on HTTP.
- The stdout reader never awaits a consumer. Each sink has a byte budget:
  8 MiB per POST stream, 1 MiB per GET or listen stream. Over budget → that
  stream is closed (POST: pending entry dropped; listen: the child gets
  `notifications/cancelled`; GET: client reopens). One slow client cannot
  stall the child or other sessions.
- Max 256 in-flight requests per bridge → 503 beyond; open listens are
  counted apart, max 64.

### Process death

1. Every pending client request gets a JSON-RPC error on its stream,
   `{"code":-32603,"message":"The server stopped while handling this request."}`,
   then the stream ends. Listen streams just end, with no response, as a
   subscription does when its transport closes; clients send
   `subscriptions/listen` again.
2. GET streams close. Pending child→client requests are dropped. Sessions
   and the initialize cache are cleared.
3. While no child runs (restarting, crashed, installing) the bridge answers
   POST with `503` + `Retry-After: <s>` and a plain-text reason. Requests are
   never queued for a child that isn't there yet. Writes into a freshly
   spawned child are fine without waiting: the stdin pipe buffers until the
   server reads.

### stderr

Split into lines, lossy UTF-8, 4 KiB line cap, pushed to `LogBook` with
`source: "stderr"`. Rate limit 100 lines/s with a burst of 200; the overflow
becomes one `(… 312 lines skipped)` line. Without it a chatty server floods
the 500-line ring and the `server:log` IPC stream. Stdout noise (non-MCP
lines) goes through the same cap and limit. Terminal escapes (CSI
colours and cursor moves, OSC titles and links) are stripped here, as are
they from stdout noise, MCP log messages and installer lines
(`stdio_bridge::strip_ansi`), so logs, details and "last words" read clean;
a line that was only escapes is dropped. The UI never strips.

### Spawning and graceful stop

Uses [`process-wrap`](https://github.com/watchexec/process-wrap) (tokio
flavour): `ProcessGroup::leader()` on Unix, `JobObject` +
`CreationFlags(CREATE_NO_WINDOW)` on Windows, `KillOnDrop` everywhere.
`npm`/`node` and `uv` spawn grandchildren, so we always kill the group, never
just the pid. Rejected: plain `tokio::process` (leaks grandchildren);
`command-group` (superseded by process-wrap).

| Step | macOS / Linux | Windows |
|---|---|---|
| 1 | close stdin (well-behaved stdio servers exit on EOF) | close stdin |
| 2 | wait 2 s | wait 2 s |
| 3 | `SIGTERM` to the process group | `TerminateJobObject` (no usable console-ctrl event without a shared console) |
| 4 | wait 2 s, then `SIGKILL` to the group | — |

4 s at most per child, all children in parallel, inside the existing 5 s
`SHUTDOWN_TIMEOUT`.

If the app itself dies: Windows job objects use `KILL_ON_JOB_CLOSE`, so the
tree dies with us. Linux: `PR_SET_PDEATHSIG(SIGKILL)` on the direct child via
`pre_exec`. macOS has no equivalent, so every spawn writes
`<app_data>/run/<name>.<generation>.json` `{pid, pgid, start_time, exe}`
(one file per run, so a predecessor still stopping after Pause → Resume
never deletes the new child's file). At startup the
manager kills leftover groups whose pid and start time still match (checked
with `sysinfo`, so a reused pid is never killed), then deletes the file. If
Quit runs out of `SHUTDOWN_TIMEOUT`, the same sweep kills what is left.

### rmcp (official Rust SDK): use it or not

**Not in the product.** At most a dev-dependency for one conformance test.

| | rmcp | hand-rolled |
|---|---|---|
| Data path | Typed models: a proxy has to implement `ServerHandler` and `ClientHandler` per method. Unknown methods and fields (vendor extensions, 2026's `server/discover`, tasks) need an rmcp release first. | `serde_json::Value` passthrough; only `id`, `method`, `progressToken` and the subscription id are looked at. |
| Session semantics | `StreamableHttpService` + `SessionManager` assume one handler instance per session; `legacy_session_mode` (default on) shows it is mid-move to 2026 stateless. Our model (N sessions → 1 child, cached handshake, id rewriting) fights it. | Exactly what we need, about 1.5–2k LOC. |
| Size and deps | Pulls axum/tower, SSE helpers, schemars and macros; we already ship hyper 1 + httparse. | No new HTTP stack. |
| Maturity | 0.x with frequent breaking changes, tracking a spec that just changed shape. | We own the churn, but it's small. |
| Stdio client (`TokioChildProcess`) | Thin; it doesn't kill process groups or job objects. | process-wrap does. |

Its value would be as an independent client test. Not added in 3a: its
dependency tree risks pulling a second rustls provider (aws-lc-rs) into the
graph, which the stack rules forbid.

## 2. Supervisor (`mcpwarp-core::processes`)

### Ownership

```rust
pub struct ProcessManager { /* cheap clone, like LogBook */ }
impl ProcessManager {
    /// 3a: no runtimes yet (3b adds them); `Launcher` is the seam tests use.
    pub fn new(launcher: Arc<dyn Launcher>, dirs: Dirs, secrets: Arc<dyn SecretStore>, logs: LogBook) -> Self;
    /// Starts (or keeps) the child for `name`; returns the bridge URL at once
    /// (the listener binds before install/spawn).
    pub async fn ensure(&self, name: &str, spec: RunSpec) -> Result<Url, ProcessError>;
    /// Pause / remove: gone from the states at once; the future resolves when the process has exited.
    pub fn stop(&self, name: &str) -> impl Future<Output = ()> + Send + 'static;
    pub fn restart(&self, name: &str);         // user "Try again"; clears the crash-loop cap
    pub fn subscribe(&self) -> watch::Receiver<BTreeMap<String, ProcessState>>;
    /// How each child is reached now (`Reach::Up(url)` / `Down{reason, retry_after}`, §10).
    pub fn subscribe_targets(&self) -> watch::Receiver<BTreeMap<String, Reach>>;
    pub async fn shutdown(&self);              // quit; bounded by the caller
}
```

Created once in `AppState::new` and passed into `EngineOptions`; it survives
`AppState::restart`. On add/enable the engine calls `ensure` and stores the
URL in `Entry.local_url`; `Route.target` comes from `local_url` for
stdio/package servers and from `Target::http_url()` for HTTP. The engine
subscribes to process states and merges them into `ServerView.process` on
publish. `ensure` with an identical spec is a no-op, so a new engine after an
endpoint change does not bounce children.

Rejected: supervisor inside the engine (an endpoint change would restart
every child); supervisor in the bridge crate (it needs config, secrets and
the install logic that belong to core).

### When a child runs

**A child runs if and only if its server is enabled locally and the app is
signed in**, whatever the tunnel or kill-switch state. Signed in means the
app's own auth state is signed in and the tunnel hasn't refused the
credentials (the states where the app shows the sign-in screen are the
signed-out ones). Started once stored credentials are loaded at app start,
on sign-in, on add and on Resume (the last two only while signed in).
Stopped on Pause, Remove, Pause all, sign-out and Quit.

- **Signing out stops children, without pausing their servers.** Sign out,
  a refresh token the service no longer accepts, and the tunnel refusing
  the credentials (`SignedOut`) all stop every child the way Pause does
  (graceful stop, pidfile removed, a "Signed out" log line); `enabled` and
  `config.json` stay as they are, and so do the servers' settings in the
  keychain. Signing in again (or the tunnel welcoming the app again)
  starts the enabled ones. Transient disconnects, backoff, "Not connected",
  the device limit and a too-old app are not sign-outs: children keep
  running.
- **An endpoint change** builds a new engine signed in or not, after
  loading that account's credentials: signed in, it keeps the same
  children; signed out, it stops them.

- **Stop all traffic does not stop children.** It closes the tunnel, which
  already cuts the only public path in; relay tasks in flight are aborted as
  today. Children are request-driven and idle without traffic, and killing
  them would add a multi-second, failure-prone step to a switch that must
  cut first and never fail. Rejected: kill children too (slower switch,
  restart cost and lost state on resume, and it doesn't add safety since the
  bridge only listens on loopback behind a random path).
- **Pause stops the child.** Paused = "not serving", so free the RAM.
- **Disabled on the dashboard:** the child keeps running (the relay answers
  503). Rejected: stopping it, because the dashboard can flip it back any
  time and a cold start (or install) would then delay the first request.
- **Registration is independent of the process.** A restarting child doesn't
  unregister; the bridge answers 503 meanwhile. Rejected: register only
  while Running (dashboard flapping on every crash).

### Restart policy

| Rule | Value |
|---|---|
| Restart on any exit while enabled, including exit code 0 | yes (a stdio server never exits by itself) |
| Backoff | 1 s, 2 s, 5 s, 10 s, 30 s (cap) |
| Backoff reset | after 60 s of uptime |
| Crash-loop cap | 5 exits with uptime < 60 s within 10 min → `Crashed{gave_up: true}`, no more automatic restarts |
| Spawn error (missing runtime, ENOENT, EACCES) | `Crashed{gave_up: true}` at once; retrying won't help |
| Install error, network (offline, DNS, refused/reset connection) | `Crashed{gave_up: false, retry_in}`: 30 s, 1 min, 5 min (cap), indefinitely |
| Install error, the installer refused (`E404`/`ETARGET`, no solution, a failed build, the 10 min timeout) | the same backoff, but `Crashed{gave_up: true}` after 3 tries ("mcpwarp couldn't install … after 3 tries. The logs say why.") |
| User "Try again" / Pause then Resume / config edit | clears the cap, starts now |

### States (core, serialised to the UI)

```rust
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProcessState {
    Installing { phase: ProgressPhase },              // downloading | installing (resolving only happens in the test step)
    Starting,                                          // spawned, < 1 s alive
    Running { pid: u32, since_ms: u64 },
    Restarting { in_ms: u64, attempt: u32, last_exit: Exit, message: Option<String> }, // message: §10
    Crashed { last_exit: Option<Exit>, message: String, gave_up: bool, retry_in_ms: Option<u64> },
    Stopped,
}
pub struct Exit { code: Option<i32>, signal: Option<String>, uptime_ms: u64 }
```

`ServerState` (tunnel registration) is unchanged. `ServerView` gains
`process: Option<ProcessState>` (`None` for HTTP servers). Two orthogonal
axes are simpler than folding process states into `ServerState`, and the UI
picks words from both (§6).

Lifecycle lines in the log book (`source: "app"`): `Installing
@scope/pkg 1.2.3`, `Starting`, `Stopped (exit code 1) after 3 s`,
`Restarting in 5 s`, `Gave up after 5 quick stops`. Arguments and env
values are never logged.

### Targets

```rust
pub enum Target {
    Http { url: Url },
    /// "Program on this computer". Runs `command` with `~` and, on Windows,
    /// %NAME% filled in; `node`, `npx`, `npm`, `uv`, `uvx` as a bare name
    /// resolve to the bundled runtimes.
    Stdio { command: String, args: Vec<String>, env_keys: Vec<String>, cwd: Option<PathBuf>,
            transport: Transport, mcp_version: McpVersionSetting },
    Package { registry: Registry, package: String, version: String,
              command: Option<String>, args: Vec<String>, env_keys: Vec<String>, cwd: Option<PathBuf>,
              transport: Transport,   // Stdio (default) | Http { port, path }: §10
              mcp_version: McpVersionSetting },
}
pub enum Registry { Npm, Pypi }
pub enum McpVersionSetting { Auto, V1, V2 }   // serde: "auto" (default, never written) | "v1" | "v2"
```

Change from ARCHITECTURE.md: `env: BTreeMap<String,String>` becomes
`env_keys: Vec<String>`; values live in the keychain (§4). `Package` stores
intent, never resolved runtime paths: the app bundle path changes on update
and under App Translocation, so the `RunSpec` (absolute program + args + env)
is resolved at every start. No saved config has a `stdio` target today
(`server_add` rejects it), so the revision is free.

## 3. Bundled runtimes

### Pins (current at time of writing, all at least two weeks old)

| Runtime | Version | Source |
|---|---|---|
| Node.js | 24.21.0 (LTS "Krypton", 2026-09-07) | `https://nodejs.org/dist/v24.21.0/` + `SHASUMS256.txt`/`.sig` |
| uv | 0.12.19 (2026-09-25) | `https://github.com/astral-sh/uv/releases/download/0.12.19/` + per-asset `.sha256` |

Re-checked 2026-10-11 for 3b: 24.21.0 is still the newest 24.x. uv moved
from 0.12.18 to 0.12.19, the newest release at least two weeks old
(0.12.20–0.12.24 and 0.13.0 are 2026-09-28 or later); take those in a later
bump. The pins live in `scripts/runtimes.lock.json`.

### Artifacts per target

| Rust target | Node archive | uv archive |
|---|---|---|
| `aarch64-apple-darwin` | `node-v24.21.0-darwin-arm64.tar.gz` | `uv-aarch64-apple-darwin.tar.gz` |
| `x86_64-apple-darwin` | `node-v24.21.0-darwin-x64.tar.gz` | `uv-x86_64-apple-darwin.tar.gz` |
| `x86_64-pc-windows-msvc` | `node-v24.21.0-win-x64.zip` | `uv-x86_64-pc-windows-msvc.zip` |
| `aarch64-pc-windows-msvc` | `node-v24.21.0-win-arm64.zip` | `uv-aarch64-pc-windows-msvc.zip` |
| `x86_64-unknown-linux-gnu` | `node-v24.21.0-linux-x64.tar.gz` | `uv-x86_64-unknown-linux-gnu.tar.gz` |
| `aarch64-unknown-linux-gnu` | `node-v24.21.0-linux-arm64.tar.gz` | `uv-aarch64-unknown-linux-gnu.tar.gz` |

`.tar.gz` and `.zip` only: macOS bsdtar, Windows 10+ `tar.exe` (bsdtar,
reads zip) and GNU tar all extract them without `xz`.

### Build script

`scripts/runtimes.mjs` (plain Node 24, no deps; Node is already required to
build the UI). Rejected: a Rust `xtask` (more code for the same job); shell
scripts (two dialects for Windows).

| pnpm script | Does |
|---|---|
| `pnpm runtimes` = `node scripts/runtimes.mjs fetch [--target <t>]` | `<t>` is a stage name (`darwin-arm64`, `win32-arm64`, `win32-x64`, `linux-arm64`, `linux-x64`) or a Rust triple; else `TAURI_ENV_TARGET_TRIPLE` (the Tauri CLI sets it for `beforeBuildCommand`, confirmed in the config reference), else the host. Downloads into `src-tauri/runtimes/cache/`, checks sha256 against `scripts/runtimes.lock.json` (a mismatch deletes the download and exits 1, which fails `tauri build`), extracts each archive into its own new folder, copies only what's needed (below), refuses symlinks in the result, signs (macOS, `scripts/sign-runtimes.sh`, a no-op without `APPLE_SIGNING_IDENTITY`), writes `src-tauri/runtimes/current/`. Idempotent: does nothing if the stage's `runtimes.json` matches the lock for `<t>` (it names the target, its Rust triple, versions and checksums, so a stage for another target or version is replaced). |
| `node scripts/runtimes.mjs check [--target <t>]` (or `--check`) | Reports what is staged, with sizes; exits 1 if `current` doesn't hold `<t>` as the lock has it. |
| `pnpm runtimes:update --node <v> --uv <v>` | Rewrites the lock from upstream: Node `SHASUMS256.txt`, verified with `gpgv` against the keyring Node publishes for it (`nodejs/release-keys`, `gpg-only-active-keys/pubring.kbx`, pinned in the script to commit `481637f8…` and its sha256, so a keyring change is a reviewed diff too; the user's own keyring is never touched; `--no-gpg` skips it), checksums checked against `^[0-9a-f]{64}$`, uv `.sha256` files. Version bumps are a reviewed lock-file diff. |

One stage, `src-tauri/runtimes/current/`, whatever the target (stage names
are Node's platform names; `runtimes.json` says which one `current`
holds). A build is for one target, so one folder is enough, and one
resource mapping in `tauri.conf.json` covers every OS and arch, next to
`"beforeBuildCommand": "pnpm runtimes && pnpm build"`:

```json
"bundle": { "resources": { "runtimes/current/": "runtimes/" } }
```

(Phase 3 first had one folder per stage, mapped per OS in
`tauri.<os>.conf.json`; that stopped working with two arches on one OS.)

`.gitignore`: `/src-tauri/runtimes/*`, `!/src-tauri/runtimes/current/`,
`/src-tauri/runtimes/current/*`, `!/src-tauri/runtimes/current/.keep`
(the cache and any old per-stage folders stay ignored). The committed
`.keep` in `current` keeps the resource path valid on a fresh clone (tauri-build
fails on a missing one), so `cargo test --workspace` and `pnpm tauri dev`
work without downloads (the app then reports the runtimes missing, §3
Resolution). tauri-build copies resources into `target/<profile>/` on every
build, so `tauri dev` finds them through the Resource dir too.

Rejected: `externalBin`. It takes single executables with a target-triple
suffix next to the main binary; Node needs its `lib/node_modules/npm` tree.
Also rejected: universal macOS builds (both arches' runtimes, about +170 MB);
ship one DMG per arch (the Tauri CI matrix already does this).

### Stage layout (bundle `Resources/runtimes/`)

```
runtimes.json      {"v":1,"target":"darwin-arm64","triple":"aarch64-apple-darwin",
                    "node":{"version":"24.21.0","sha256":"…","exe":"node/bin/node",
                            "npm_cli":"node/lib/node_modules/npm/bin/npm-cli.js",
                            "npx_cli":"node/lib/node_modules/npm/bin/npx-cli.js",
                            "npm":"node/bin/npm","npx":"node/bin/npx"},
                    "uv":{"version":"0.12.19","sha256":"…","exe":"uv/uv","uvx":"uv/uvx"}}
node/bin/node      (Windows: node/node.exe, npm at node/node_modules/npm)
node/bin/npm  node/bin/npx   shims (Windows: node/npm.cmd, node/npx.cmd from upstream)
node/lib/node_modules/npm/…
node/LICENSE
uv/uv  uv/uvx      (Windows: uv.exe uvx.exe; uvw.exe is left out)
.keep
```

Copied rather than pruned: the node binary, npm and Node's `LICENSE`; so
`include/` (64 MB), `share/`, `CHANGELOG.md`, `README.md`, corepack and the
upstream `bin/npm`, `bin/npx`, `bin/corepack` symlinks never reach the
stage (resource copying is not guaranteed to keep symlinks; the script
refuses any). mcpwarp itself never calls `npm`/`npx` by name, but servers,
npm lifecycle scripts and wrappers do (`sh -c 'npx …'`), so the stage has
regular-file shims in their place, on the child's `PATH` through the node
bin dir: `node/bin/npm` and `node/bin/npx` are executable `#!/bin/sh`
scripts that take their folder from `${0%/*}` (`dirname` only for a
slash-less `$0`, so a `PATH` without `/usr/bin` still works) and
`exec "$bin/node" "$bin/../lib/node_modules/npm/bin/{npm,npx}-cli.js" "$@"`;
on Windows upstream's `npm.cmd`/`npx.cmd` are copied next to `node.exe`
(they find `node.exe` and `node_modules\npm` beside themselves). Unlike
upstream's `npm.cmd`, which hands over to a globally installed npm under
the npm prefix when there is one, the Unix shim always runs the bundled
npm. `Runtimes::load` counts Node as present only when both launchers
exist and are executable, and `runtimes.mjs` restages when they're missing,
lack the exec bit or differ from what the script writes. npm's own
`docs/` and `man/` are dropped (`npm help` is never called); npm 11.19.0
ships no test folders. uv's archives carry no license
file, so there is no `uv/LICENSE-*`. Paths come from `runtimes.json`, so
Rust has no per-OS layout logic.

### Resolution at runtime

The Tauri layer (`src-tauri/src/runtimes.rs`) picks the first folder with a
`runtimes.json`, in debug builds only: `MCPWARP_RUNTIMES_DIR` (tests, dev),
then `src-tauri/runtimes/current` (so a fresh `pnpm runtimes` wins over
a stale copy tauri-build left in `target/debug/runtimes`); then
`app.path().resolve("runtimes", BaseDirectory::Resource)`. A debug app
built on another machine has no such source folder and uses its
resources. The folder found goes through `dunce::simplified`: on Windows
Tauri canonicalizes the exe, so the resource folder comes as
`\\?\C:\Program Files\mcpwarp\runtimes`, and cmd.exe can't run the
`npx.cmd`/`npm.cmd` shims from a `PATH` entry like that (a server's
`spawn('npx', …, {shell: true})` fails with "The system cannot find the
path specified"). `mcpwarp_core::processes::Runtimes::load` reads the
manifest into `Runtimes { node: Option<Node{version, exe, npm_cli, npx_cli}>, uv: Option<Uv{version, uv, uvx}> }`
with absolute paths, checking each file exists (and, on Unix, is
executable) and that no manifest path leaves the folder. A manifest whose
`triple` isn't the one `mcpwarp-core` was compiled for (its `build.rs`
passes Cargo's `TARGET` in) loads as neither runtime, with a warning:
after `pnpm runtimes --target linux-arm64` on a Mac, `tauri dev` and the
runtime tests report them missing instead of failing every spawn with an
exec-format error, and a release bundled with the wrong stage reports them
missing too. Resolved once at
startup, logged (`bundled runtimes dir=… node=… uv=…`) and handed to the
`ProcessManager` (`with_runtimes`). A runtime that's missing is `None`;
custom commands then fall back to the system's tools (3a behaviour, below);
package servers go to
`Crashed{gave_up:true, message:"This copy of mcpwarp is missing its Node.js/Python tools. Reinstall mcpwarp."}`,
and `server_add`/`package_test` for a package refuse with that message.

In a custom command, a bare `node`, `npm`, `npx`, `uv`, `uvx`, `python` or
`python3` runs the bundled tool: `npm`/`npx` as `node <npm_cli|npx_cli> …`,
`python…` as `uv run --no-project python …` (uv fetches a managed CPython
into `UV_PYTHON_INSTALL_DIR` on first use, about 25 MB; verified with
`uv run --no-project python -c … -x`, trailing arguments reach Python).
Unix matches the name exactly; Windows ignores case and a trailing
`.exe`/`.cmd` (`NPX.cmd` → npx). A path, any other name, or a name whose
runtime is missing runs as given.

At every start, a custom command's `command`, `args` and `cwd` get a leading
`~` filled in, and on Windows also `%NAME%` for the variables the child
environment copies anyway (`INHERITED_WINDOWS`); anything else stays as
typed. The config keeps what was typed. Values from the keychain are never
filled in. A path that isn't there gives up at once with "Couldn't find …"
(`processes/program.rs`). A `.bat`/`.cmd` is handed to Rust's `Command` as
the program itself, so std escapes its arguments; mcpwarp never builds a
`cmd.exe` line. `cmd /c …` typed by the user runs as an ordinary program.

Resource dirs: macOS `<app>/Contents/Resources`, Windows the install dir,
Linux `/usr/lib/mcpwarp` (deb/rpm) or the AppImage mount (changes per run,
which is fine because we resolve every launch).

mcpwarp itself always runs npm as `node <npm_cli> …`, never through the
`npm`/`npm.cmd` shims. That skips the `.cmd` problem on Windows (batch
files need `cmd.exe`, and Rust's `Command` refuses or mangles some
arguments for `.bat`/`.cmd` since the 2024 "BatBadBut" fix). The shims are
only for what the child itself runs by name.

### Child environment

Start from an empty env (`LaunchSpec.clear_env`), copy an allow-list, then
set ours. Built by `mcpwarp_core::processes::runtimes::child_env`; this
replaces 3a's "inherit everything + Homebrew on `PATH`".

| Group | Variables |
|---|---|
| Inherited everywhere (if set, names matched ignoring case) | `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LC_*`, `TZ`, `TMPDIR`; proxies `HTTP(S)_PROXY`, `ALL_PROXY`, `NO_PROXY` (and their lowercase forms); CA bundles `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NODE_EXTRA_CA_CERTS` |
| Inherited on Linux | `DISPLAY`, `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS` |
| Inherited on Windows | `SystemRoot`, `SystemDrive`, `windir`, `ComSpec` (npm scripts need it), `PATHEXT`, `OS`, `USERNAME`, `USERDOMAIN`, `COMPUTERNAME`, `USERPROFILE`, `HOMEDRIVE`, `HOMEPATH`, `PUBLIC`, `ALLUSERSPROFILE`, `APPDATA`, `LOCALAPPDATA`, `TEMP`, `TMP`, `ProgramData`, `ProgramFiles`, `ProgramFiles(x86)`, `ProgramW6432`, `CommonProgramFiles`, `CommonProgramFiles(x86)`, `PROCESSOR_ARCHITECTURE`, `NUMBER_OF_PROCESSORS` |
| `PATH` | `<node bin dir>` (node and the npm/npx shims), `<uv dir>`, then the OS defaults (`/usr/bin:/bin:/usr/sbin:/sbin`; Windows `<SystemRoot>\System32;<SystemRoot>`), then on macOS always `/opt/homebrew/bin:/usr/local/bin` (Finder-launched apps lack them, and servers shell out to `docker`, `git` and the like). A package's own bin dir (`node_modules/.bin`, or uv's `bin/`) comes first of all. Only when a bundled runtime is missing (a dev build without `pnpm runtimes`) the app's own `PATH` follows |
| npm | `npm_config_cache=<cache>/npm`, `npm_config_prefix=<data>/npm-global`, `npm_config_userconfig=<data>/npmrc` (isolated from the user's `~/.npmrc`), `npm_config_update_notifier=false`, `npm_config_fund=false`, `npm_config_audit=false`, `npm_config_loglevel=warn`, `NO_UPDATE_NOTIFIER=1` |
| uv | `UV_CACHE_DIR=<cache>/uv`, `UV_PYTHON_INSTALL_DIR=<data>/python`, `UV_PYTHON_PREFERENCE=only-managed`, `UV_NO_CONFIG=1`, `UV_NO_PROGRESS=1`, `UV_TOOL_DIR=<data>/uv-tools`, `UV_TOOL_BIN_DIR=<data>/uv-tools/bin` (so a custom command's `uv tool install` never writes to `~/.local`); 3c overrides the last two per install (§4) |
| Removed | everything else, e.g. `NODE_OPTIONS`, `NODE_PATH`, `PYTHONPATH`, `PYTHONHOME`, `VIRTUAL_ENV`, `npm_config_*`, cloud credentials, and `SSH_AUTH_SOCK` on purpose (a server has no business using the user's SSH keys). Tests feed a fake parent env with `AWS_SECRET_ACCESS_KEY`, `SSH_AUTH_SOCK` and friends and assert they're absent |
| Server's own | the user's env vars (from the keychain), applied last; they may override any of the above |

No `CI=1`: it isn't needed for quiet npm/uv (the settings above do that)
and it changes how some programs behave.

`<data>` = Tauri app-data dir (`~/Library/Application Support/io.mcpwarp.desktop`),
`<cache>` = app-cache dir (`~/Library/Caches/io.mcpwarp.desktop`). Caches
may be purged by the OS; installed packages and uv's Python never go there.
`UV_PYTHON_INSTALL_DIR` never changes after first use (uv venvs keep
absolute interpreter paths).

**Python interpreter:** uv is bundled, CPython is not. On the first PyPI
install uv downloads a managed CPython (about 20–30 MB compressed) into
`<data>/python`, inside the same networked install step as the package. See
open question 2.

### Size budget (design-time estimate; 3b's measurement below)

| Piece | Unpacked | In installer (compressed) |
|---|---|---|
| Node, pruned (`bin/node` 116 MB + npm 16 MB + license) | ~133 MB | ~23 MB (the full `.tar.xz` incl. headers is 27 MB) |
| uv + uvx | ~35 MB | ~15 MB |
| **Total added per arch** | **~170 MB on disk** | **~40 MB DMG** |

Windows archives are smaller (Node zip 38 MB), Linux larger (Node tar.gz
58 MB). Budget: +45 MB per installer, +180 MB installed. 3b checks this.

**Measured in 3b** (darwin-arm64, Node 24.21.0, uv 0.12.19, after the copy
rules above). `node scripts/runtimes.mjs check` reports smaller numbers
(node 125.7, uv 35.8, total 161.5 "MB"): it sums file bytes and divides by
1024², so its "MB" are MiB of file content, while `du` counts allocated
disk blocks:

```sh
du -sk src-tauri/runtimes/darwin-arm64/node src-tauri/runtimes/darwin-arm64/uv
#   133028 node   (bin/node 122,129,232 B; npm 13 MB after docs/man)
#    36668 uv     (uv 37,194,640 B + uvx 351,952 B)
tar -czf - -C src-tauri/runtimes darwin-arm64 | wc -c        # 59,084,800
# pnpm tauri build --debug --bundles app,dmg, with and without the runtimes
# (baseline: --config '{"build":{"beforeBuildCommand":"pnpm build"},"bundle":{"resources":null}}')
#   .app  72.38 MiB -> 233.98 MiB   (+161.6 MiB)
#   .dmg  17,402,666 B -> 76,310,393 B   (+58.9 MB, +56.2 MiB)
```

| Piece | Unpacked (measured) |
|---|---|
| Node, pruned | 129.9 MiB (`du`: 133,028 KiB) |
| uv + uvx | 35.8 MiB (36,668 KiB) |
| **Total** | **165.7 MiB on disk, +58.9 MB DMG** |

The installed size is within the +180 MB budget; **the DMG is over the
+45 MB budget by ~14 MB.** The estimate above assumed xz-like compression;
the DMG uses zlib (UDZO), close to `.tar.gz` (Node's own darwin-arm64
`.tar.gz` is 52.9 MB vs 27 MB `.tar.xz`). Options, not taken in 3b: an
LZFSE/LZMA DMG (`hdiutil convert -format ULFO|ULMO` after bundling), or
accept ~+60 MB. Debug and release app binaries differ, so the absolute
sizes above are debug; the delta is the runtimes alone.

### macOS signing and notarization

Measured: the upstream `node` is signed by the Node.js Foundation with
hardened runtime, **but carries `com.apple.security.get-task-allow`**, which
notarization rejects. So `node` must be re-signed by us. `uv` is Developer
ID-signed by its publisher with hardened runtime; re-sign it anyway so every
nested binary has one identity and a secure timestamp.

**Verified in 3b** on the extracted `node-v24.21.0-darwin-arm64.tar.gz` and
`uv-aarch64-apple-darwin.tar.gz` (0.12.19):

```sh
codesign -d --entitlements - src-tauri/runtimes/darwin-arm64/node/bin/node
#   allow-dyld-environment-variables, allow-jit, allow-unsigned-executable-memory,
#   disable-executable-page-protection, disable-library-validation,
#   com.apple.security.get-task-allow = true      <- present: must be re-signed
codesign -dvvv src-tauri/runtimes/darwin-arm64/node/bin/node
#   Authority=Developer ID Application: Node.js Foundation (HX7739G8FX)
#   flags=0x10000(runtime), Timestamp=8 Sep 2026
codesign -dvvv src-tauri/runtimes/darwin-arm64/uv/uv     # (uvx the same)
#   Authority=Developer ID Application: OpenAI OpCo, LLC (2DC432GLL2)
#   flags=0x10000(runtime), no entitlements
```

So the claim holds: `get-task-allow` is there and node must be re-signed.

Also settled in 3b (from the tauri-bundler source,
`crates/tauri-bundler/src/bundle/macos/app.rs`): the bundler signs
frameworks, `externalBin`, the main binary and the `.app` itself, but **not
files under `Resources`** (`copy_resources` adds nothing to the sign list).
So it never re-signs node with the app's entitlements, and nested binaries
must be signed by us before `tauri build`. Unsigned local builds keep the
upstream signatures intact (`codesign -v --strict` on the bundled node
passes; JIT runs).

The entitlements file is `src-tauri/Entitlements.plist` (allow-jit,
allow-unsigned-executable-memory, disable-library-validation), used only by
`scripts/sign-runtimes.sh` for node. It is deliberately **not** referenced
from `bundle.macOS.entitlements`: Tauri never re-signs `Resources`, so
that would do nothing for node and would only loosen the main app's
hardened runtime (the app's own WebView JIT runs in WebKit's processes, not
ours). The main app keeps Tauri's default entitlements. The signing
identity comes from `APPLE_SIGNING_IDENTITY` only (never in the config);
Tauri reads the same variable.

| Entitlement | Why |
|---|---|
| `com.apple.security.cs.allow-jit` | V8 JIT under hardened runtime |
| `com.apple.security.cs.allow-unsigned-executable-memory` | V8 (upstream Node sets it) |
| `com.apple.security.cs.disable-library-validation` | load third-party native addons (`.node` files from npm, e.g. `better-sqlite3` prebuilds) that aren't signed by our team |

Dropped from upstream: `get-task-allow` (notarization),
`allow-dyld-environment-variables`, `disable-executable-page-protection`
(add back only if a JIT crash shows up in 3b testing).

**Deploy-time re-signing.** `pnpm runtimes` (the `beforeBuildCommand`)
runs `scripts/sign-runtimes.sh src-tauri/runtimes/current` on macOS
after staging, and again on an already-staged tree, so setting the identity
later still signs. Without `APPLE_SIGNING_IDENTITY` it prints a line and
exits 0. With it:

```sh
codesign --force --options runtime --timestamp \
  --entitlements src-tauri/Entitlements.plist -s "$APPLE_SIGNING_IDENTITY" <stage>/node/bin/node
codesign --force --options runtime --timestamp -s "$APPLE_SIGNING_IDENTITY" <stage>/uv/uv <stage>/uv/uvx
codesign --verify --strict <each>
```

`--force` replaces upstream's signature (dropping `get-task-allow`,
`allow-dyld-environment-variables`, `disable-executable-page-protection`).
The npm/npx shims are shell scripts, not Mach-O, so they need no signature.
Then `APPLE_SIGNING_IDENTITY=… APPLE_ID=… APPLE_PASSWORD=… APPLE_TEAM_ID=… pnpm tauri build --target aarch64-apple-darwin`
signs and notarizes the app around the already-signed runtimes.

Signing `--deep` is discouraged (Apple's guidance; it applies one set of
options and entitlements to every nested binary, which would strip node's
JIT entitlement or put it on uv) and neither we nor Tauri use it for
signing: nested code is signed explicitly, inside out (node, uv and uvx by
`sign-runtimes.sh` first, then Tauri signs the main binary and finally the
`.app`, whose seal covers the already-signed files under `Resources`).
`--deep` appears below only in `codesign --verify`, where it means "check
everything nested", which is what we want. Check afterwards:
`codesign --verify --deep --strict mcpwarp.app`, `spctl -a -vv mcpwarp.app`,
`codesign -d --entitlements - mcpwarp.app/Contents/Resources/runtimes/node/bin/node`
(allow-jit present, get-task-allow absent), then run a custom command
`npx -y @modelcontextprotocol/server-everything` from the installed app.
Not done in 3b: no signing identity or notarization credentials here.
Files that npm/uv download at runtime aren't quarantined (we're not
sandboxed and don't set `LSFileQuarantineEnabled`), so Gatekeeper never
sees them.

### Windows notes

`node.exe`, `uv.exe`, `uvx.exe` run directly; uv's tool executables are
`.exe` trampolines (fine). `CREATE_NO_WINDOW` on every child, or each server
flashes a console. Install paths under `%APPDATA%\io.mcpwarp.desktop\packages\…`
can hit `MAX_PATH` with deep `node_modules`; that's why install dirs are a
hash (`packages\npm\<hash8>`, §4), not the package name, and why
`npm_config_cache` sits directly under the cache dir. No re-signing needed (Authenticode
is not checked on nested exes); SmartScreen only looks at the installer.

Checked in 3d (by reading the code and a Windows `cargo check`):

- **No console windows.** Every child goes through
  `stdio_bridge::ChildProcess::spawn`, which adds `CREATE_NO_WINDOW` and a
  job object: server children (`StdioServer`), package-test children (the
  same `Launcher`) and installers (`ProcessRunner`). Console grandchildren
  (npm's `cmd.exe`, uv's Python) attach to that windowless console instead
  of opening one; to be confirmed on a VM. The only other spawn is the
  gated test's own `std::process::Command`.
- **Tree kill.** process-wrap's `JobObject` sets
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` when `KillOnDrop` is also wrapped
  (ours is), so the tree dies with the app, installers included; stop uses
  `TerminateJobObject`.
- **Path length.** `%APPDATA%\io.mcpwarp.desktop\packages\npm\<hash8>\` is
  about 75 characters plus the user name, leaving ~180 for npm's (flat)
  `node_modules`. npm and uv themselves are not limited by `MAX_PATH`
  (Node's `fs` and Rust's std both use `\\?\` paths); what remains at risk
  is a server's own native code that opens deep paths, which no layout of
  ours can fix.
- **Spaces and quoting.** npm runs as `node.exe <npm_cli> …` from an
  argument array (Rust's `Command` quotes each one); nothing builds a
  `cmd /c` string (`cmd` appears only in the snippet parser, which strips
  it). CI runs the gated runtime test with `USERPROFILE`, `TMP` and the
  runtimes dir all under a folder with a space (`.github/workflows/ci.yml`).

### Linux notes

**glibc floor: 2.35** (Ubuntu 22.04, Debian 12 and newer). The app binary
links against the glibc of the machine that builds it, and releases build
on `ubuntu-22.04`, the oldest GitHub runner, so the floor moves up with that
image (a newer release runner, or GitHub retiring 22.04); that is higher than what the
bundled tools need (Node 24's official linux-x64 build: glibc ≥ 2.28,
kernel ≥ 4.18, built on RHEL 8; uv's `x86_64-unknown-linux-gnu`:
manylinux_2_17, glibc ≥ 2.17; uv's `aarch64-unknown-linux-gnu`:
manylinux_2_28, glibc ≥ 2.28). The arm64 build runs on `ubuntu-22.04-arm`
(glibc 2.35 too), so the floor is the same on both arches. No musl/Alpine.

**Exec bits survive, no `chmod` at startup.** From the tauri-bundler source:
resources are copied with `std::fs::copy` (keeps the mode on Unix); the
deb's data tar is written with `tar`'s `HeaderMode::Deterministic`, which
keeps `0755` for any file with the user exec bit and `0644` otherwise; the
AppImage is built from the same data dir. The stage has `0755` on `node`,
the npm/npx shims, `uv` and `uvx` (from the archives, and the shims are
written with that mode). A `chmod` fallback would not work anyway: the deb
installs root-owned files under `/usr/lib/mcpwarp`, and the AppImage mount
is read-only. If a bit is ever lost, `Runtimes::load` treats the tool as
missing and the app says "missing its Node.js/Python tools. Reinstall
mcpwarp." The release workflow checks the modes in the built deb
(`dpkg-deb -c`) and the extracted AppImage. AppImage resources live in a
per-run mount; resolved each launch.

## 4. Package model and install flow

### Inputs

| Field | Required | Notes |
|---|---|---|
| Registry | yes | npm or PyPI |
| Package | yes | npm name incl. scope; PyPI project name |
| Version | no | empty = latest at install time; the **resolved exact version is stored** and never floats |
| Arguments | no | list, one per line in the UI; `~` and `~/…` mean the home folder (README snippets assume a shell; none runs here) |
| Env vars | no | name → value; values go to the keychain |
| Command | no (advanced) | which executable of the package to run when it has several |
| Working folder | no (advanced) | default `<data>/servers/<name>/` (created). GUI apps start in `/`, where servers that write files would fail. |

### Env values: keychain, all of them

Every env value goes to the OS keychain; `config.json` keeps names only.
One keychain item per server: service `io.mcpwarp.desktop`, account
`server-env:<name>`, value a JSON object of `{NAME: value}`. Cap 2 KB
total (Windows Credential Manager limit ~2.5 KB), checked on save. Reuse the
`auth::store` keyring wrapper behind a `SecretStore` trait.

Rejected: a "secret" checkbox per variable (non-technical users can't judge
it, and ARCHITECTURE.md already rules secrets out of `config.json`);
deferring (README snippets put API keys in env, so day one needs it).
Arguments are stored in plain `config.json`; the form says to put keys under
env vars instead.

Write order: keychain first, then config; if the config save fails, the
keychain item is deleted. Remove: config first, then keychain.

### How a package runs: pre-install, then run the binary

| | Pre-install (chosen) | `npx --yes pkg@ver` / `uvx pkg` (rejected) |
|---|---|---|
| Cold start | ~0.2–1 s (node + script) | 2–10 s: registry round-trip every launch, longer on a cache miss |
| Offline | runs | fails for unpinned versions; pinned works only while the cache survives (OS can purge Caches) |
| Reproducible | exact version + lockfile on disk | re-resolves dependencies, so a transitive update can break a working server |
| Crash loop | restarts are cheap | each restart hits the registry |

**npm.** Install dir `<data>/packages/npm/<hash8>/` where `hash8` =
first 8 hex of sha256(`name@version`), plus `.mcpwarp.json`
`{registry, package, version, bins: [{name, path}], installed_at}` (every
program, so a server's Command picks at start). The install runs in place
and `.mcpwarp.json` is written last as the commit marker; a dir without it
is half-done and is wiped and reinstalled (crash-safe). Not a temp dir
renamed at the end: uv's virtualenvs keep absolute paths and break when
moved, so both registries do it the same way. Command:
`node <npm_cli> install --prefix <dir> --omit=dev --no-audit --no-fund --loglevel=http -- <pkg>@<exact>`
(`http` level so each fetch streams as a progress line; `--` so nothing
after it reads as an option, and npm names may not start with `-`
anyway). `<exact>` is full semver for npm
(`MAJOR.MINOR.PATCH[-pre][+build]`), checked on the registry's
`dist-tags.latest` too before it reaches argv or the dir key.
Install scripts run (native prebuilds need them; the trust warning covers
it). The binary comes from `node_modules/<pkg>/package.json` `bin`: the
user's Command if set, else a string or the single entry, else the entry
named like the unscoped package, else the test returns `choose_command`
with the options. Run as `node <dir>/node_modules/<pkg>/<bin-path> <args…>`
(directly when the file is a native executable), not via the `.bin` shim
(symlink on Unix, `.cmd` on Windows).

**PyPI.** Per-install tool dir `<data>/packages/pypi/<hash8>/` with
`UV_TOOL_DIR=<that>/tools`, `UV_TOOL_BIN_DIR=<that>/bin`;
`uv tool install -- <pkg>==<exact>` with `UV_COMPILE_BYTECODE=1`, so the
first start doesn't spend the test's 25 s hello compiling bytecode. PyPI names are PEP 503-normalised
for the install key and the lookup URL (`Mcp_Server` and `mcp-server` share
one install); versions match as exact strings (`1.0` and `1.0.0` are
different installs, though PEP 440 calls them equal). A per-install dir lets two servers use
different versions of one package (uv keeps one version per tool dir). The
binary is the user's Command, else the single executable in `bin/`, else
the one named like the package (PEP 503-normalised). Run it directly, with
the per-install `UV_TOOL_DIR`/`UV_TOOL_BIN_DIR` in its environment too.
Rejected: `uvx`/`uv tool run` (ephemeral envs in the purgeable cache, same
problems as npx).

**Resolving "latest"** happens in Rust, before installing, from the registry
JSON APIs (`https://registry.npmjs.org/<pkg>`, `https://pypi.org/pypi/<pkg>/json`)
via the existing reqwest client. That is fast, gives a typo check and
description for the form, and npm's `bin` list. Answers are capped at
32 MB. Private registries are out of scope (open question 5 if they
matter).

**Install dirs** are shared by servers with the same `name@version` and
garbage-collected when no server references them (on remove, and at
startup, skipped when the config was moved aside or is from a newer app).
They're never deleted while a child of theirs runs or is still stopping,
while they're being installed, or (the last test's install, kept from
before its install starts) until a server starts from it. Per dir, under
the same lock an install takes to start (and every `ensure` takes before
it even looks for an install), GC asks whether a server, a stopping child
or the last test uses it and checks the installs in progress, removes the
marker, then renames the dir to `packages/.trash-*`; the trash is deleted
after the loop, with no lock held. One GC runs at a time (a tokio mutex,
so startup and remove GCs don't race on the trash); leftover `.trash-*`
dirs (a crash mid-delete) are swept at startup. So an install never starts
in a dir being deleted, and a crash never leaves a marker on a half-deleted
tree. Two servers installing the same `name@version` at once share one
install: a per-key lock, the second waits and reuses it.

**At start**, the supervisor checks `.mcpwarp.json`. Missing (the folder was
deleted, or an install failed earlier) → `Installing` (needs network) →
`Starting`. Offline → `Crashed{gave_up:false}` with install backoff. A
Pause or Remove during an install cancels it (the installer's process group
is stopped and the half-done dir removed). Quit does the same to a test:
`ProcessManager` holds the running test's cancel switch, its `shutdown`
cancels the test and waits for it inside `SHUTDOWN_TIMEOUT`, and the test's
child has a pidfile (`run/.package-test.<n>.json`) like a server's, so the
sweep covers it after a crash. So does every installer, for saved servers
and tests alike (`run/.install.<n>.json`, named after the installer
program, removed when it ends).

### Test step

Like the HTTP probe, but it installs and runs:

1. Resolve the version (registry API).
2. Install (as above), streaming npm/uv stderr lines as progress.
3. Start a temporary bridge + child (not registered, not in config).
4. Through the bridge's HTTP endpoint: `server/discover` first (2026-07-28);
   a server that is not modern gets `initialize` (2025-06-18, the probe's
   version), `notifications/initialized`, `tools/list` (follow
   `nextCursor`, capped at 10 pages), `DELETE`; a modern one is listed
   statelessly. A server whose `initialize` is refused after a non-modern
   answer to discover gets `server/discover` once more (it may have been
   slow to start). Extends `probe.rs` with
   `probe_tools(url) -> {info, tools: Vec<String>}` so it shares the
   JSON/SSE parsing.
5. Stop the child (graceful stop), keep the install for Add.

| Phase | Timeout |
|---|---|
| Install | 10 min hard cap; the UI shows progress and Cancel |
| Start to `initialize` response | 25 s (`HELLO_TIMEOUT` in `package_test.rs`; each request's client timeout is 5 s past it). Short on purpose: a server that starts a web server instead never answers. 25 because the bridge's `init_hold` (20 s from the `initialize`'s arrival, which comes after the client's 5 s discover budget) runs out just as the test gives up, so the two change together |
| `tools/list` | 30 s |

Results: `ok{package, version, server_info, tool_count, tool_names[..20]}`,
`choose_command{package, version, options}`, `not_found{detail}` (no such
package or version), `install_failed{detail, log_tail}`,
`start_failed{phase: install|start, detail}` (this computer wouldn't start
a program: the installer, i.e. this copy's npm or uv, or the package's
program, or there was no local port for it; `detail` is the reason, from
the same words as a server row's "Couldn't start", or the missing-tools
line when the bundled tool isn't there),
`exited{exit, log_tail}` (the most common: a missing API key makes the
server exit at once), `not_mcp{detail, log_tail}`,
`timeout{phase: install|hello|listing, log_tail}`,
`looks_like_http{port: number|null, log_tail}`, `cancelled`. `log_tail`
= last 20 lines of the installer's or the server's own output. A failed
answer followed by the child exiting within 1 s is reported as `exited`.
A hello timeout with the child still running whose output reads like a web
server starting (`http_chatter`: case-insensitive `listening`, `mapped {`,
`started on`, `server running`, `running on http`, `listening on http`,
`available at http`, or `port N` as a word of its own; a bare URL is not a
sign, since servers print the APIs they call; lines mentioning `stdio`,
`stdin` or `stdout` don't count) is `looks_like_http`, with the first port
(80 and up) from an `http://` or `https://host:port` or a `port N` in that
output. Such a package can be run as a web server instead (§10), which
adds `not_listening` and `no_endpoint` and a `transport` on `ok`.

### Trust warning (shown in every package add form, above Install)

> **This runs someone else's code on your computer.**
> A package can read and change your files and use your internet
> connection, just like an app you install. mcpwarp can't check what it
> does. Only add packages from people you trust.
>
> ☐ I trust this package

Install and Add stay disabled until it's ticked. Not persisted: each add
asks again.

## 5. Config schema and Core ↔ UI contract

### `config.json`

```json
{
  "version": 2,
  "servers": [
    {"name":"echo","target":{"type":"http","url":"http://127.0.0.1:3000/mcp"},"enabled":true},
    {"name":"github","enabled":true,
     "target":{"type":"package","registry":"npm","package":"@modelcontextprotocol/server-github",
               "version":"2025.4.8","args":[],"env_keys":["GITHUB_PERSONAL_ACCESS_TOKEN"]}},
    {"name":"fetch","enabled":true,
     "target":{"type":"package","registry":"pypi","package":"mcp-server-fetch","version":"2025.4.7",
               "command":"mcp-server-fetch","args":["--ignore-robots-txt"],"env_keys":[]}}
  ],
  "traffic_stopped": false,
  "keep_awake": false
}
```

- `version`: missing = 1. v1 → v2 is additive, so there's no transformation,
  but `AppConfig::load` runs every file through a `migrate(value, from)`
  hook so the next change has a place to go. Writes always emit `version: 2`.
- **Forward compatibility:** a `target` with an unknown `type` does not
  fail the whole file. `ServerConfig` keeps it as raw JSON
  (`Target::Unknown(serde_json::Value)`, re-serialised unchanged), and the
  row shows "Needs a newer version of mcpwarp".
- **Downgrade:** a phase-2 build reading a v2 file with a package target
  fails to parse, moves the file aside and says so (its existing behaviour).
  No silent loss; accepted.
- Optional fields (`command`, `cwd`, empty `args`/`env_keys`) are omitted
  when empty.
- `mcp_version` on a package or stdio target: `"auto"` (default, never
  written), `"v1"` or `"v2"` (§0, "The MCP version setting"). A build that
  doesn't know the key ignores it, runs the server on Automatic, and drops
  the key the next time it saves the config.
- A package or stdio target whose `mcp_version` is anything else (another
  string, or not a string) is kept like a target with an unknown `type`:
  `Target::Unknown`, written back unchanged, not run; the other servers in
  the file load. On an http target the key is not part of the shape and is
  ignored like any other unknown field, whatever its value.

### Types

```ts
type Registry = "npm" | "pypi";
type Transport = { mode: "stdio" } | { mode: "http"; port?: number; path?: string }; // §10
type McpVersionSetting = "auto" | "v1" | "v2"; // §0
type Target =
  | { type: "http"; url: string }
  | { type: "stdio"; command: string; args: string[]; env_keys: string[]; cwd?: string; transport?: Transport;
      mcp_version?: McpVersionSetting }
  | { type: "package"; registry: Registry; package: string; version: string;
      command?: string; args: string[]; env_keys: string[]; cwd?: string; transport?: Transport;
      mcp_version?: McpVersionSetting }
  | { type: "unknown" };
type Exit = { code: number | null; signal: string | null; uptime_ms: number };
type ProcessState =
  | { state: "installing"; phase: "downloading" | "installing" }
  | { state: "starting" }
  | { state: "running"; pid: number; since_ms: number }
  | { state: "restarting"; in_ms: number; attempt: number; last_exit: Exit; message: string | null }
  | { state: "crashed"; last_exit: Exit | null; message: string; gave_up: boolean; retry_in_ms: number | null }
  | { state: "stopped" };
type ServerView = { name; target: Target; enabled; state: ServerState; process: ProcessState | null;
                    mcp_version: "v1" | "v2" | "not_v1" | null };
type LogLine = { seq; name; ts; line; source: "app" | "stderr" | "stdout" };
```

### Commands (UI → Rust), additions and changes

- `server_add(name, target)`: `target` also accepts
  `{type:"package", registry, package, version?, command?, args?, env?: Record<string,string>, cwd?}`
  (a missing or non-exact `version` is resolved to the latest before
  saving; refused when the runtimes aren't bundled. No `test_id`: installs
  are keyed by `name@version`, so a server finds a tested install by itself;
  a missing one installs in the background and the row shows Installing) and
  `{type:"stdio", command, args?, env?, cwd?}`. Env values go to the keychain,
  names to config.
- `program_check(command, args, cwd)` → `{program, args, cwd, kind}` with
  `kind: "path" | "looked_up" | "built_in"` (then also `tool`): what a custom
  command would run, filled in, for the confirmation; rejects with what to
  fix. It starts nothing and saves nothing.
- `program_pick()` → `null | {path} | {app}`: the system's file picker. For a
  macOS `.app`, `path` is the one executable inside whose name contains
  "mcp"; `app` is the app's name when there isn't exactly one.
- `package_lookup(registry?, input)` →
  `{found:true, registry, package, version, latest, versions: string[], description, homepage, bins: string[] | null, parsed}` |
  `{found:false, reason:"not_found"|"no_version"|"offline"|"invalid", detail, parsed}`.
  Takes what the user typed or pasted (parsed by the same rules as
  `packages.ts`, §6), not a bare name, so a snippet is looked up as is;
  `parsed` is what was read from it (null if nothing). What the input says
  (`npx`, `uvx`, a scope) beats `registry` (the toggle). `versions` (recent
  stable, newest first, ≤ 20) is for the version picker that comes later.
- `package_suggest(registry, text)` → `{name, version, description?}[]`:
  autocomplete for the Package field from npm's search
  (`GET <npm>/-/v1/search?text=<text>&size=25`, reading
  `objects[].package.{name, version, description, keywords}`), at most 8,
  packages whose name or keywords contain "mcp" first, npm's order kept
  otherwise. Names and versions are checked like typed ones; 15 s timeout,
  2 MB answer cap. Always `[]` for PyPI (no public search API), for under
  two characters, and on any failure. Lookups and searches share one HTTP
  client held by `ProcessManager` (`lookup`, `suggest`), so typing reuses
  its connections.
- `package_test(test_id, spec)` → `PackageTestResult` (§4), resolves when the
  test ends. `spec` is the `server_add` package shape. `test_id` is a UUID
  minted by the UI so it can cancel and match progress events. One test at
  a time; a new one cancels the old. The test is registered before any
  check runs, so a cancel sent meanwhile isn't lost.
- `package_test_cancel(test_id)`: kills the install or child; the result
  comes back `cancelled`. An id that isn't the running test is remembered
  (the last 16), since the cancel can overtake its `package_test`: a test
  that then begins under it ends `cancelled` at once, before any lookup,
  install or child.
- `server_restart(name)`: restart the child now and clear the crash-loop
  cap. No-op for HTTP servers.
- `server_set_env(name, env: Record<string, string | null>, renames?: Record<string, string>, transport?: Transport, mcp_version?: McpVersionSetting)`: upsert, `null`
  deletes; `transport` sets direct or web server and `mcp_version` the MCP
  version setting (§0) in the same save (§10),
  so one Save restarts the child once; `renames` (`{old: new}`, applied first) moves a saved value to a
  new name, since the UI never has the values; saves names to config and values to the keychain; restarts the
  child if it's running (not when nothing changed). If saving the config
  fails, the old keychain values are restored. Values are never returned to
  the UI. (Editing other
  fields = remove and re-add, except the transport and the MCP version
  setting: optional `transport` and `mcp_version` here; a general
  `server_update` waits for a real need.)
- `runtimes_status()` →
  `{node: {present, version, path}, uv: {present, version, path}, debug_build}`
  (`version`/`path` null when missing; `path` is the executable). Settings
  shows it as one "Runtimes" line ("Node 24.21.0 · uv 0.12.19"; when
  missing, "not bundled: run pnpm runtimes" in a debug build and "not
  bundled: reinstall mcpwarp" otherwise, or "Node 24.21.0 · uv missing (…)"
  for one). The "Program on this computer" hint names only the tools whose
  runtime is present.
- `snapshot` gains `features: {runtimes: boolean}`
  (also the `features` command); `runtimes` means **both** Node.js and uv
  are bundled, false if either is missing (it gates the package card in
  3c, which needs both).
- `server_remove`, `server_set_enabled` and Pause all now also stop/start
  children (through the engine → `ProcessManager`). Removing a package
  server then collects unused installs.

### Events (Rust → UI)

- `servers:changed`: `ServerView.process` included; the full list as today.
- `package:progress`: `{test_id: string | null, name: string | null, phase: "resolving"|"downloading"|"installing"|"starting"|"hello"|"listing", line?: string}`.
  Test installs carry `test_id`; background installs of saved servers carry
  `name` (and also log to that server's log book, minus npm's per-fetch
  `http` lines). `line` is an installer line or, during a test, a line of
  the server's own output, tagged with the phase the test is in; phases
  never go back.
- `server:log`: gains `source`: `"stderr"`, `"stdout"` (non-MCP output and
  the server's MCP log messages), `"app"` for everything else.

## 6. UI

### SourceCards

"From a package" becomes live (`onpackage` prop), the description stays:
"Install a server from npm or PyPI and run it here." If `features.runtimes`
(3b) is false, it is disabled with the tag "Not in this build". The third
card, "Program on this computer" ("Run an MCP server that's already
installed here."), always shows; its form is in UX.md.

### AddServerSheet

Steps become `choose | local | package | command`. The package form is its
own component (`PackageForm.svelte`) so the sheet stays a router; the
existing HTTP form is unchanged. Sheet title "From a package", width 560.

**Fields and copy**, top to bottom:

1. **Package** (one input for a name or a pasted snippet; this replaces a
   separate paste box and package field). Placeholder
   `npx -y @modelcontextprotocol/server-filesystem ~/Documents`. Parsed in
   `src/lib/packages.ts` and in Rust (`processes::packages::input`), both
   run `tests/fixtures/package-input.json`. The input keeps exactly what
   was pasted or typed; the form never rewrites it while parsing. A pasted
   (or, on leaving the field, typed) snippet fills Options, Settings,
   Program and Name below (`refill`). The first fill, or one for another
   package or registry, fills all of them, the snippet's env rows
   replacing the rows (none in the snippet: none left). After that, a
   paste or leaving the field changes only what the text now says
   differently than at the last fill, field by field, so typed values
   elsewhere stay: an edit that reads the same (a space, `-y` for `--yes`,
   only the version, the same snippet pasted again) changes nothing, and
   new options replace only Options. Settings merge (`mergeRows`): rows the
   snippet didn't fill stay; a setting it still names keeps the row's
   value unless the snippet's own value changed to a real one (not a
   placeholder); one it no longer names goes unless a value of the user's
   own was typed there; one it names anew is added. The version is the
   Version field's own (4). The line under the input says what it was
   read as (3). Placeholder env values like `<YOUR_TOKEN>` are dropped by
   the form, not the parser (which returns what was pasted). Several JSON
   servers: the first by name.
   - `npx [-y|--yes] <pkg>[@ver] [args…]`, `npm exec …`, `pnpm dlx …`, `yarn dlx …` → npm (a `--` right after the package is dropped)
   - `uvx [--from X] <pkg>[==ver|@ver] [args…]`, `uv tool run …`, `pipx run …` → PyPI
   - `npm i -g <pkg>`, `pip install <pkg>`, `uv tool install <pkg>`, `uv pip install <pkg>`, `pipx install <pkg>` → registry and name only (value flags like `-r file`, `--target dir` skipped)
   - any of these behind `cmd /c` or `cmd /k` (Windows snippets)
   - a bare `@scope/pkg[@ver]` → npm, `pkg==ver` → PyPI, `pkg[@ver]` → the toggle decides
   - Claude-Desktop-style JSON (`{"mcpServers":{"x":{"command","args","env"}}}`,
     `servers`, or the inner object) → also fills name and env names (values
     too, if present); numbers and booleans in `args`/`env` become strings
     as JavaScript's `String(n)` spells them (`3000.0` → `3000`, `2.50` →
     `2.5`), on both sides,
     objects or arrays there are refused
   - `--index-url`, `--extra-index-url`, `--default-index`, `--index`,
     `--registry`, `--with`, `--python` (and uvx's `-p`/`-w`), and extras
     (`pkg[cli]`) → refused: "Custom registries and extra packages aren't
     supported." (not silently dropped, since the server wouldn't get them)
   - `docker …` → "Docker servers aren't supported yet."
   - `node …`, `python …`, a path → "That's a command, not a package. Use
     “Program on this computer” instead."
   - **Suggestions** (npm only): while a partly typed name (≥ 2 characters,
     no snippet, no version) is in the field, `package_suggest` (debounced
     300 ms, stale answers dropped by sequence number) fills a listbox under
     it (`role="listbox"`/`"option"`, focus stays in the input). Down/Up
     move and wrap, Enter picks, Esc closes the list and stops there (the
     list is not a layer, so the same Esc doesn't close the sheet); leaving
     the field closes it. Picking fills the name and its version and the
     usual lookup runs. Nothing shows for PyPI (no search API).
2. **Where it's from**: segmented control "npm (JavaScript)" | "PyPI (Python)",
   following the input while it names the registry. When a command (`uvx
   …`, `npx …`, a JSON snippet) named it, picking the other one by hand
   turns the input into just the package name, so the two never disagree;
   when the name itself does (`@scope/x`, `pkg==1.0`), the other one is
   disabled, with the hint "Set by what you typed."
3. As you type (debounced 400 ms) → `package_lookup` with the raw input; a
   lookup answer counts only for the current input and registry, and Test
   waits for one in flight. Below the package input: "Found:
   @modelcontextprotocol/server-github 2025.4.8 on npm. GitHub API tools."
   or "No npm package called “x”." or "Can't check npm right now
   (offline?)." The line never contradicts the Version field: the version
   shows only when it's the one a test would install (the latest for an
   empty field) and the lookup knows it (the one looked up, or the
   latest), else "Found: @modelcontextprotocol/server-github on npm. …";
   "npm has no version X of “y”." shows only while the Version field still
   asks for X. A miss shows only once the lookup settled and the user paused typing for
   800 ms, left the field, or pressed Test only / Add server; until then the
   neutral hint stays, so it never flashes red mid-word.
4. **Version**: a plain field (the dropdown comes later). It follows the
   version the input names (`pkg@1.2.3`, `uvx pkg==1.2.3`), live as the
   text changes, a new one replacing even a typed one; taking it out of
   the text empties the field (unless another was typed) for the lookup's
   latest. The latest goes in once per package, never over a typed one or
   the text's own version, so a field cleared by hand stays cleared until
   the package changes. A miss empties it too, unless typed or named by
   the text. An edit that changes neither package nor named version leaves
   the field as it is, typed or cleared, and so does text that doesn't
   parse for a moment (an unfinished JSON edit): only text that parses to
   another package counts as one (the same goes for "Run as web server"
   and a program picked from a test's list); an emptied input does. It
   belongs to one package: another package name or registry starts it
   over (a typed one too), so Add can never pin one package's version on
   another. Add sends the version the test resolved;
   "Add anyway" sends the field's version when exact, else none (Rust
   resolves the latest), like the test did.
   Hint: "mcpwarp keeps this version and never updates it by itself. For
   another version, remove the server and add it again." (A server's
   Settings sheet has no Version field.)
5. **Options for the server**: textarea, one per line. Hint: "Most servers
   need none. Don't put keys here; use Settings below."
6. **Settings** (env vars): rows `NAME` = `value` (masked, eye toggle), "+
   Add setting". Hint: "Keys and tokens the server's instructions mention,
   like GITHUB_TOKEN. Kept in your system keychain."
7. **More options** (collapsed): "Program to run" (a select once a test said
   `choose_command`, and Test stays off until one is picked; else text) and
   "Working folder" (must be a full path, checked in the form). A command
   that refuses (bad folder, no runtimes) shows its own words, not
   "Couldn't install".
8. **Name**: auto-suggested from the package (strip scope, `mcp-server-`,
   `server-`, `-mcp`, `-mcp-server`; lowercase; invalid chars → `-`; ≤30;
   unique), same validation and hint as the HTTP form.
9. **Trust warning** with checkbox (§4), last, right above the buttons.

**Footer** (styled like the HTTP sheet's: note on the left, quiet buttons,
one primary): Cancel (Stop while a test runs) · "Test only" (quiet: install
and test, don't add) · **Add server** (primary, always). The note reads
"mcpwarp installs and tests it before adding it." until a test passed.
"Add server" installs, tests and adds in one go (`package_test`, then
`server_add` with the version the test resolved; no new command), in the
same progress panel with a fifth step "Adding it"; a test that already
passed for exactly this form is not run again. If the test fails after the
install worked (`exited`, `not_mcp`, `looks_like_http`, a hello or listing
`timeout`), the panel shows the failure and the footer becomes the note
"mcpwarp will keep trying to start it after you add it." · Cancel · "Add
anyway" (secondary), until the form changes. Install failures offer no
"Add anyway", and neither does `start_failed`: a program this computer
won't start wouldn't start once added either (the row would sit at
"Couldn't start").

**Test panel** (replaces the HTTP form's probe line):

```
●  Finding the package      ✓
●  Downloading and installing   (spinner)        Show details ▾
○  Starting it
○  Saying hello
○  Adding it                (only under "Add server")
```

Under "Add server" a passed test reads as a step: "Saying hello  Works: 12
tools", then "Adding it" runs, with no big result line.

"Show details" reveals the live npm/uv lines (mono, last 200). Cancel stays
active throughout. Outcomes:

| Result | Line | Detail |
|---|---|---|
| ok | ● **Works: 12 tools** | `read_file, write_file, list_directory…` (first 8) · server name and version |
| choose_command | This package has more than one program. | select → "Test again" |
| install_failed | ● **Couldn't install** | "Check the package name and your internet connection." + Copy details |
| start_failed | ● **Couldn't start it** (at "Starting it"), or **Couldn't install** for the installer (at the install step) | the reason only, e.g. "This computer doesn't allow running “node”." |
| exited | ● **It stopped right away** | "Its last words:" + last stderr lines. "If its instructions mention a key or token, add it under Settings and test again." |
| not_mcp | ● **It started, but didn't answer like an MCP server** | Check the package name; some packages need an option to start in server mode. |
| timeout | ● **It took too long to answer** | phase-specific line ("It didn't say hello within 25 seconds.", plus for PyPI "A first Python run can be slow; try again.") + Copy details |
| looks_like_http | ● **This one runs as a web server** | "It started, but it opened a web address on port 3000 instead of talking to mcpwarp directly. mcpwarp can run it that way." (no port clause when none was found) + its last words + **Run as web server** (§10) |
| not_listening, no_endpoint | §10 | web server mode only |

### Server row

Local label: `npm · server-github 2025.4.8` / `PyPI · mcp-server-fetch 2025.4.7`
/ `command · my-server` (custom). Servers that run here (package or custom
command) get a **Settings** button among the row's inline buttons; it opens
a sheet with the env rows (saved values show as empty "saved; type to
replace" fields, since values never come back to the UI) and saves through
`server_set_env`. Status words come from `serverStatus` in
`words.ts`. If the server is enabled and `process` isn't `running`, the
process word wins; otherwise the existing tunnel words apply. With traffic
stopped, local process failures still show (like `failed` today).

MCP version: right after the local label, a stdio server's row names the
MCP version its process speaks, `MCP v1` or `MCP v2`, a muted, mono label in
a hairline chip, while the process is running and the version is known. On
Automatic it is known once a first app has connected, or at the 15 s
deadline, from which a silent server shows `MCP v1`; a late answer may turn
that into `MCP v2` without a restart, and an `initialize` that was in flight
then may turn it back into `MCP v1` (§1). A server set to v1 or v2 shows that
version from its start. Nothing shows while it is unknown, nor for a web
server or an HTTP server. The label's tooltip and a line in the server's
Settings sheet give the dated form: `MCP v2 (2026-07-28)`, `MCP v1
(2025-11-25 and earlier)`. The bridge reports `BridgeEvent::McpVersion` when
the version first becomes known and again only if it changes, never once the
bridge is closed; the process manager forgets it when the child respawns,
exits, stops or is replaced by a config edit, and the snapshot carries it as
`ServerView.mcp_version` (`"v1"`, `"v2"`, `"not_v1"` or `null`).

`"not_v1"`: a server set to v1 whose child rejected the 2025 `initialize`
naming only 2026 versions (§0). It shows no label and no dated line; while
the process runs, the row's status is "Needs attention" (bad, as for a failed
server) with the detail "This server doesn't speak MCP v1. Set its MCP
version to Automatic in Settings." and no action button. It goes with the
run, like any version.

| Process state | Word (tone) | Detail line | Actions |
|---|---|---|---|
| installing | Installing… (busy) | "Downloading the package. The first time can take a minute." | Logs |
| starting | Starting… (busy) | — | Logs |
| restarting | Restarting in 5 s (busy) | "It stopped unexpectedly (exit code 1). mcpwarp is starting it again." (or its `message`, e.g. "Its web address didn't open within 25 s. mcpwarp is trying again.", §10) | Logs |
| crashed, gave_up, after exits | Keeps stopping (bad) | "It stopped 5 times in a few minutes, so mcpwarp stopped trying. The logs may say why." | **Open logs**, Try again |
| crashed, spawn error | Couldn't start (bad) | the message ("This copy of mcpwarp is missing its Node.js/Python tools. Reinstall mcpwarp.") | Try again |
| crashed, install failed | Couldn't install (bad) | "Check your internet connection. Trying again in 1 min." | Logs, Try again |
| stopped (paused) | Paused (idle) | as today | |
| stopped (enabled, e.g. while quitting) | Stopped (idle) | — | |
| running | existing words (Online / Connecting / Rejected…) | | |

Exit wording: a code → "(exit code N)"; a signal → "(the system stopped
it)". "Try again" calls `server_restart`; it reuses the row's existing retry
slot, so no new button is added. Logs: the server's lines (`source:"stderr"` or
`"stdout"`) are mono, dimmed and tagged, app lines regular.

## 7. Testing strategy

No network in any default test. Everything binds `127.0.0.1:0`.

| Layer | How |
|---|---|
| Fake server | `stdio_bridge::testing::FakeServer` (feature `test-util`, as ws-mixer does): an in-process MCP server over any `AsyncRead/AsyncWrite`. The same code ships as bin `fake-mcp` (`src/bin/fake-mcp.rs`), reached from `crates/stdio-bridge/tests/*` via `env!("CARGO_BIN_EXE_fake-mcp")`. Pure Rust, all three OSes. Flags: `--exit-on-start CODE`, `--stdout-noise`, `--stderr-flood`, `--ignore-eof`, `--ignore-sigterm`, `--grandchild` (spawns a sleeper to test tree kill), `--close-stdout`, `--era modern` (a 2026-07-28 server; without it, 2025), `--http` (a web server package, §10); nothing lives past 60 s. Server→client requests, progress, logging and dying mid-request are tools (`sample`, `ping_client`, `progress`, `log`, `notify`, `exit`), not flags. The bin includes the same file via `#[path]`. |
| Bridge, pipe layer (unit, in-process duplex) | id rewriting under concurrent sessions with clashing ids; initialize caching; 404/400 rules; 2026 stateless passthrough; progress token mapping; routing server→client requests; cancellation both ways; budgets (slow GET consumer dropped, others unaffected); oversize line; stdout noise; batch rejection; Host/token checks; SSE vs JSON by `Accept`. |
| Bridge, process layer (integration, `fake-mcp`) | graceful stop order and timings (`--ignore-eof`, `--ignore-sigterm`); grandchild killed with the group/job; in-flight requests get the error on child death; stderr rate limit; exit code/signal reporting. |
| Supervisor (core, unit) | `trait Launcher` with a scripted fake child; `tokio::time::pause()` for backoff; crash-loop cap; reset after 60 s uptime; spawn error = no retry; install backoff; pause/resume/remove stop and start; `ensure` with the same spec is a no-op; shutdown is bounded. |
| Engine + relay + bridge (core) | ws-mixer `Stream::new_in_memory` → relay → bridge over the in-process fake: a public POST reaches the child, SSE streams back, session header round-trips, 503 while restarting. |
| Installs (core, unit) | `InstallRunner` is the seam: a fake runner writes the layout npm/uv would from the job alone (no processes, no network). Checks bin resolution (string/object/several/Command/PEP 503), install dir naming, the marker and reinstall of a half-done dir, two installs of one `name@version` at once, cancel, progress order, GC (busy and in-use dirs kept), the installer command lines. Registry lookups run against wiremock. The test step runs through `FakeLauncher` + the in-process fake MCP server. |
| Pidfile sweep | spawn `fake-mcp`, write the pidfile, "restart" the manager, assert killed; a pidfile with a mismatched start time is left alone. |
| UI (vitest) | `packages.ts`: paste parsing (npx/uvx/JSON/docker/command cases), name suggestion; `words.ts`: process-state words. |
| Gated integration | `MCPWARP_PACKAGES_TEST=1 cargo test -p mcpwarp-core --test packages -- --nocapture` after `pnpm runtimes` (or with `MCPWARP_RUNTIMES_DIR=<stage>`). Network: with the bundled Node/uv and everything under a temp data dir, runs the real test step for `@modelcontextprotocol/server-everything` (npm) and `mcp-server-fetch` (PyPI, uv fetches a managed Python), asserts tools > 0, starts both as servers from the tested installs, removes them and checks GC deleted both installs. Real packages instead of local fixtures: the npm path install and uv's Python download need the network anyway, and real packages catch registry and `bin` shapes fixtures wouldn't. CI runs it after `pnpm runtimes` on each OS, nightly and on a manual run (it hits npm and PyPI); the runtime test (`MCPWARP_RUNTIMES_TEST=1`, no registry) runs on every push. |
| Conformance | Not in 3a: rmcp's dependency tree risks a second rustls provider (aws-lc-rs). |

## 8. Delivery plan

The app stays shippable after each chunk: phase-2 behaviour is untouched
until the package card goes live in 3c.

### 3a: bridge, supervisor, config (size L, ~40%)

- `crates/stdio-bridge` (both layers, `fake-mcp`, tests).
- `mcpwarp-core::processes` (ProcessManager, restart policy, pidfile sweep,
  `SecretStore` for env), engine wiring (`local_url`, `ServerView.process`,
  stop/start on pause/remove/quit), `Target` revision with `env_keys`,
  `config.version = 2`, `Target::Unknown`.
- Tauri: `server_restart`, `server_set_env`, `features`, log `source`,
  shutdown runs engine and manager concurrently inside `SHUTDOWN_TIMEOUT`.
- UI: "Custom command" card + form (command, args, env, name) behind
  a developer switch; process words on the row. (Since changed: everyone has
  it, as "Program on this computer", and the switch is gone.)
- Runtimes: none yet. A custom command runs what's on the system (`node`
  from Homebrew etc.). Its environment is the app's own plus the user's env
  values; on macOS `/opt/homebrew/bin` and `/usr/local/bin` are appended to
  `PATH` (Finder-launched apps lack them). Working folder defaults to
  `<app_data>/servers/<name>/`. Env isolation comes with 3b.

Acceptance: `cargo test --workspace` and clippy clean on macOS. Manually:
custom command `npx -y @modelcontextprotocol/server-everything` (system
Node) reachable at its public URL from MCP Inspector and one real remote
client, with tools/list and a long-running tool streaming progress. Killing
the child shows Restarting then Online; `--exit-on-start` shows "Keeps
stopping" after 5 tries; Pause leaves no process (`pgrep -f server-everything`
empty); Quit leaves none; force-quitting the app then relaunching sweeps the
leftover. Stop all traffic leaves the child running and the row reads
"Stopped". Endpoint change in Settings doesn't restart the child (same pid).

### 3b: bundled runtimes (size M, ~15%)

- `scripts/runtimes.mjs`, `scripts/runtimes.lock.json`, entitlements plist,
  `.gitignore`, `tauri.conf.json` resources and `beforeBuildCommand`,
  `Runtimes` resolution in the Tauri layer, child env isolation,
  `runtimes_status`. Bare `node`/`npx`/`uvx` in a custom command resolve to
  the bundled ones.

Acceptance: fresh clone, `cargo test --workspace` passes with no runtimes.
`pnpm tauri build --target aarch64-apple-darwin` produces a signed, notarized
DMG; `spctl -a -vv` accepts the app; `codesign --verify --deep --strict`
passes. From the installed app, on a Mac without Node or Python, a custom
command `npx -y @modelcontextprotocol/server-everything` works (proves JIT
entitlements survived signing). DMG grows by ≤ 45 MB. Lock-file checksum
mismatch fails the build. x86_64 DMG built the same way.

### 3c: packages and test step (size L, ~35%)

- `Target::Package`, the npm/uv install manager, registry lookup,
  `package_lookup`, `package_test`/`_cancel`, `package:progress`, install GC,
  `probe_tools`.
- UI: live "From a package" card, `PackageForm.svelte`, paste parsing, trust
  warning, test panel, env editing on the row (a "Settings" inline button
  opening a sheet), row label and words.
- Gated integration test with the fixtures.

Acceptance: from a clean install with the network on, a non-technical
tester adds `@modelcontextprotocol/server-filesystem` (npm, with a folder
argument) and `mcp-server-fetch` (PyPI) by pasting README snippets only,
sees "Works: N tools", and both come online. The same two start with the
network off after a relaunch. Missing GitHub token → "It stopped right
away" with the server's own error. Removing the last server using a package
deletes its install dir. A smoke test of 10 popular stdio servers (list kept
in the test plan) passes through the bridge with two concurrent remote
sessions each.

### 3d: Windows and Linux builds (size M, ~10%)

- CI matrix (GitHub Actions + tauri-action): macOS arm64,
  windows-x64, linux-x64 (no macOS x86_64, §9 decision 4); bridge
  integration tests run on all three; the gated runtime test runs after
  `pnpm runtimes` on each.
- Windows: job object, `CREATE_NO_WINDOW`, short install paths, `node.exe
  npm-cli.js` invocation verified with spaces in the user profile path.
- Linux: exec bits in deb/AppImage, glibc floor documented.

Delivered: `.github/workflows/ci.yml` (fmt, clippy, `cargo test
--workspace`, the aws-lc-rs check, `pnpm check`, `pnpm test` on
`macos-latest`, `windows-latest`, `ubuntu-latest`; then `pnpm runtimes
--target <triple>` and the runtime test, on Windows under a profile path
with a space; the package test nightly or on a manual run),
`.github/workflows/release.yml` (tauri-action, draft release: macOS arm64
DMG, Windows NSIS + MSI, Linux deb + AppImage; Apple signing and
notarization wired but off until the secrets exist; Windows signing a
placeholder) and [RELEASING.md](RELEASING.md). Both workflows build
against `ws-mixer` and `ws-mixer-mcpwarp` from crates.io (RELEASING.md,
"ws-mixer version"). A `prepare` job checks the version against the tag,
then creates the one draft release the builds upload into. Every action
is pinned by commit SHA, with Dependabot (`.github/dependabot.yml`)
proposing bumps weekly.

Acceptance: installers build on all targets; on a Windows VM and an Ubuntu
VM the 3c acceptance flow passes without polish work. No console windows on
Windows. Quitting kills the whole tree on both.

Verified locally (macOS arm64, 2026-10-11):

- The five gates and `cargo tree -i aws-lc-rs` (absent) on macOS.
- `cargo check -p stdio-bridge --all-targets` for `x86_64-pc-windows-msvc`
  and `x86_64-unknown-linux-gnu` (the Windows-only `CREATE_NO_WINDOW` /
  `JobObject` code compiles). `mcpwarp-core` can't be cross-checked from a
  Mac: ring's C build needs the target's C headers. CI covers it.
- Linux for real in `rust:1.92-bookworm` (glibc 2.36, also the MSRV):
  `cargo test -p stdio-bridge -p mcpwarp-core` and the since-removed
  `mcpwarp-proto` crate (PHASE4-TRANSPORT.md), 223 passed
  (process groups, `PR_SET_PDEATHSIG`, grandchild kill, pidfile sweep).
- The runtime test from a runtimes dir whose path has a space in it
  (`MCPWARP_RUNTIMES_DIR`), shims and `npm-cli.js` included.
- By reading: every spawn gets `CREATE_NO_WINDOW` + kill-on-close job
  (§3 Windows notes); no `cmd /c` strings; deb/AppImage keep exec bits
  (§3 Linux notes); tauri-action's signing behaviour with missing secrets
  (RELEASING.md).
- Both workflows pass `actionlint` 1.7.12 (incl. shellcheck).

Left for CI's first push and the VMs:

- `src-tauri` (Tauri, WebView2/webkit2gtk) and `mcpwarp-core` building and
  testing on Windows; the Tauri crate on Linux.
- The runtime test on Windows (`node.exe`, `npm.cmd`/`npx.cmd` through
  `cmd /C`, all on spaced paths) and on Linux; the package test on all
  three (first nightly).
- Installers building on all three; exec bits in the real deb and AppImage
  (checked in `release.yml`); signed and notarized DMG once the secrets
  exist.
- On VMs: no console windows (also for grandchildren of npm/uv), Quit and a
  killed app taking the whole tree with them, the 3c flow.

## 9. Open questions

Answered 2026-10-11 by the product owner; the questions are kept for context.

| # | Decision |
|---|---|
| 1 | No. "Stop all traffic" closes the tunnel only; child processes keep running. |
| 2 | No bundled CPython. uv downloads it on the first PyPI install. A later version picker per package is wanted (a dropdown to change the pinned version), so keep the version pin a first-class field. |
| 3 | Updates are explicit only: an "Update available" action the user clicks. Never automatic. |
| 4 | Separate installers. Phase 3 ships macOS arm64, Windows x64, Linux x64 (deb + AppImage). No macOS x86_64 until users ask; no universal build. Later: Linux arm64 (deb + AppImage) and Windows arm64 (NSIS + MSI) ship too. |
| 5 | Custom command stays developer-only. Reversed 2027-01-02: everyone gets it, as "Program on this computer". Still no support for private registries or the user's `~/.npmrc` / `uv.toml`. |

1. **Should "Stop all traffic" also stop package servers?** This doc says
   no: the tunnel closing already cuts the public path, and the switch stays
   instant. If you want it to mean "stop everything mcpwarp runs", it adds a
   kill-children step (bounded, after the cut) and a second resume path.
2. **Bundle a Python interpreter too?** As designed, uv is bundled but
   CPython is downloaded by uv during the first PyPI install (+20–30 MB
   download once; the network is needed for that install anyway). Bundling
   CPython adds ~70–90 MB per installer and a second notarization target,
   but PyPI servers then need nothing from the internet except the package.
   Your "bundled, not downloaded" call may or may not cover this.
3. **Package updates:** pin forever (this doc), offer an "Update available"
   action on the row (adds a periodic registry check and a reinstall flow,
   about +1 chunk in 3c), or update automatically on restart (not
   recommended: a working server can break silently).
4. **Which installers ship in phase 3?** Assumed: separate macOS arm64 and
   x64 DMGs (no universal build), Windows x64, Linux x64 (deb + AppImage).
   Adding Windows arm64 and Linux arm64 is mostly CI time; universal macOS
   costs ~+170 MB installed.
5. **Should "Custom command" reach regular users?** First assumed
   developer-only; since 2027-01-02 yes, with its own trust copy and a file
   picker. It widens what support has to explain. Related
   default: npm/uv ignore the user's `~/.npmrc` and `uv.toml`, so private
   registries don't work. Say if corporate users matter.

## 10. HTTP-mode packages

Some npm/PyPI MCP servers only serve Streamable HTTP on a port (NestJS
ones, for example). The test step already told them apart
(`looks_like_http`, §4) but left the user at a dead end. Now mcpwarp runs
them: installed and supervised exactly like a stdio package (same
supervisor, pidfile, restart policy, install GC), but with no bridge. It
tells the child a port, waits for it to listen, finds the MCP path, and
points the existing HTTP relay route at `http://127.0.0.1:<port><path>`.

### Config

```rust
pub enum Transport {                    // serde: tag "mode", lowercase
    Stdio,                              // default
    Http { port: Option<u16>, path: Option<String> },
}
// Target::Package { …, transport: Transport }   #[serde(default)]
// Target::Stdio   { …, transport: Transport }   (custom command, same mechanism)
```

```json
{"type":"package","registry":"npm","package":"nest-mcp","version":"1.0.0",
 "transport":{"mode":"http","path":"/mcp"}}
```

- `Stdio` is the default and is never written (`skip_serializing_if`), so
  existing v2 files parse and round-trip unchanged: no version bump.
- `port: None`: mcpwarp picks a free loopback port when the child is
  first started in an app run (and again after a settings change);
  `Some(p)`: fixed, because the user set it or the test saw that the
  program ignores `PORT` (see Test step).
- `path: None`: found at start; `Some`: the user's override (or what the
  test found).
- Validation: port 1–65535; path starts with `/`, printable ASCII, no
  spaces or `#`, ≤ 512 bytes (`valid_http_path`).
- `ServiceKind` stays `stdio` for packages and custom commands whatever
  their transport: the tunnel sees HTTP either way and `kind` describes
  where the server comes from.

### Starting it (`ProcessManager::ensure` / `supervise`)

| Step | What happens |
|---|---|
| Port | `port` from config, else a free one: bind `127.0.0.1:0`, read the port, release it, and skip it if `port_taken` says otherwise. A picked port is never the one of a child being replaced; a fixed one is the same port, so the new child waits (≤ 10 s in all) for the old supervisor to finish and then for the port to be free: on macOS a child another server spawns at that instant can inherit the old socket for a moment, since close-on-exec isn't set atomically there. |
| Taken? (before every launch) | `port_taken`: something accepts a TCP connect on `127.0.0.1:<port>` or `[::1]:<port>` (a connect that lands on itself, because the OS picked `<port>` as the probe's own source port, doesn't count: picked ports come from the same ephemeral range), or `0.0.0.0:<port>` can't be bound. A loopback bind alone isn't a test: std sets `SO_REUSEADDR`, which on macOS lets it succeed next to a socket on `0.0.0.0` or `[::]` (Node's default). A picked port that's taken is replaced by a new one. A **fixed** port that's taken fails at once, without starting anything: `Crashed{gave_up: true}`, "Port N is in use by another program. Close it, or set another port under More options." Another program's listener is never mistaken for the child. |
| URL returned at once | `http://127.0.0.1:<port>/mcp` (or the user's path): its address, provisional until the path is found. The route stays down until then (below). |
| Spawn | `StdioServer::start_web`: same process group / job object, `KillOnDrop`, pidfile and graceful stop as a stdio child. Env as for stdio plus `PORT=<port>` last (it wins over a `PORT` in the user's settings). Stdin stays open and unused; stdout and stderr lines go to the log book (`stdout` / `stderr` sources). Stdio children get no `PORT`. |
| Readiness | Every 100 ms, in this order: a TCP connect to `<port>` (`127.0.0.1`, then `[::1]` for servers that bind `localhost` and get only IPv6); then, for the test step, the port hint; then a port its output announces. `PORT` comes first: it is the one mcpwarp knows is free. Announced means a line with a serving sign (`listening`, `running on`, `started on`, `available at`, `server running`) and a port (`announced_port`, stricter than `http_chatter`: lines about connecting to something never count). Ports that were already listening before the launch (a hint, or a port the child chose itself last time) are ignored. The whole wait is bounded by `RestartPolicy::ready_timeout`, 25 s like `HELLO_TIMEOUT`. |
| Not listening in time | Logged ("Nothing listened on port N within 25 s"), child stopped (`Outcome::NotReady`). Always a quick exit for the backoff and the crash-loop cap. The row reads "Restarting in N s" with "Its web address didn't open within 25 s. mcpwarp is trying again." (`ProcessState::Restarting.message`), and after the cap "Couldn't start" with "Its web address never opened, so mcpwarp stopped trying. …" (no exit code: mcpwarp stopped it, so its signal says nothing). |
| Path | The first start runs the same discovery `server_discover_http` uses: `probe::discover_with` over `probe::DISCOVERY_PATHS` (`/mcp`, then `/`) with a loopback client; a user path is probed as is. Later starts probe the path found before once, and fall back to discovery if it doesn't answer. |
| No MCP endpoint | Child stopped, `Crashed{gave_up: true, message}`: "Nothing on port N answered like an MCP server (mcpwarp tried /mcp, /). The logs may say why." Parked until "Try again" or a config change. The row reads "Couldn't start" with that line. A web page answering 200 at `/` is no MCP endpoint. |
| Running | `Running`, and the route up, after every start once it listens and the path answers (not after the 1 s timer the stdio children use). |
| Nothing persisted | `ensure` never writes the config; the test step decides what is saved. |

**While a web server child is down** (installing, starting, restarting,
gave up, stopped), its route is marked down: the relay answers 503 with
`Retry-After` and a public reason ("The server is restarting.", "The
server couldn't start." and so on, never local details), like a bridge
does, and never connects to the port. Otherwise any local program that
bound the dead child's port would receive the tunnel's public requests.

### Route following

Chosen: **keep the port, publish up and down.**

1. The supervisor keeps the assigned port in its own state (`WebWire`)
   and passes it again on every restart within the app run. Only if it
   is taken (another program grabbed it while the child was down) a new
   free one is picked; a fixed port is never moved (it fails instead).
2. How each child is reached is a `Reach`: `Up(url)` or
   `Down{reason, retry_after}`. A bridged child is always `Up` at its
   bridge URL. A web server child starts `Down`, goes `Up` at its
   address (possibly a port it chose itself, plus the found path) once
   it answers, and goes `Down` again as soon as it exits, or before a
   graceful stop begins (it may still listen while stopping).
   Changes go through `Inner::set_reach`, which updates `Proc`
   (`ensure` with the same spec returns its address, e.g. to a new engine
   after an endpoint change; `ProcessManager::reach(name)` returns the
   current `Reach`) and the `ProcessManager::subscribe_targets()` watch
   (`BTreeMap<name, Reach>`). Every write to that watch happens under the
   processes lock (always taken first), after the generation check, so a
   replaced or stopped supervisor can't overwrite its successor's entry
   or bring back a removed one. The engine selects on it and, for enabled
   process servers, sets the route's `target` and `down`
   (`relay::RouteDown`); a server missing from the map (after a manager
   shutdown) counts as down. The map is never sent to the UI (a bridge URL
   carries its token).

Rejected: reporting the URL through `ProcessState` (the UI would see
loopback URLs, and a bridge's token); a loopback proxy in front of the
child so the route never changes (a second hop and a second listener for
something a watch solves).

Test: `engine::tests::a_web_server_childs_route_follows_it_across_a_restart`
kills the child and takes its port while it waits to restart. It checks
that the public URL answers 503 with `Retry-After` and never reaches the
squatter, then that the route and a public request land on the new port.

### Test step

`TestSpec` gains `transport` and `port_hint`. For `Transport::Http`:
install → check a fixed port isn't taken → start with `PORT` → wait for
the port (also watching `port_hint`, unless something already listened
there before the start) → find the path → `probe_tools` there → stop.
Phases map onto the existing list: resolving → downloading → installing
→ starting → hello (waiting for the port and the first probe) → listing.
A cancel ends any of these at once.

| Result | When |
|---|---|
| `ok{…, transport}` | Works. `transport` is what to save: `{mode:"stdio"}` for a stdio test; for a web server `{mode:"http", path:<found>, port}` with `port` only if the user fixed it or the program listened somewhere other than its `PORT` (it ignores `PORT`, so its own port is kept). |
| `port_in_use{port}` | The fixed port is another program's; nothing was started. |
| `not_listening{port, log_tail}` | Nothing listened within 25 s. |
| `no_endpoint{port, tried, log_tail}` | It listens, but no path in `tried` answered `initialize`. |
| `exited`, `not_mcp`, `timeout`, `cancelled` | As for stdio. |

### UI

The happy path needs no idea of transports. A user types the package and
presses Add server; if the test ends in `looks_like_http`, the panel says
so in plain words and offers one primary button:

| Result | Line | Detail | Action |
|---|---|---|---|
| looks_like_http | **This one runs as a web server** | "It started, but it opened a web address on port 3000 instead of talking to mcpwarp directly. mcpwarp can run it that way." (no port clause when none was found) + its last words | **Run as web server** (primary; the footer's Add server turns secondary), Add anyway as before |
| port_in_use | **Port N is taken** | "Another program on this computer is using port N, so mcpwarp didn't start it there. Close that program, or set another port under More options (or leave Port empty) and test again." | More options opens; no Add anyway |
| not_listening | **Its web address never opened** | "It started, but nothing answered on port N within 25 seconds. If its instructions name a port, set it under More options and test again, or check its instructions (README) for what it needs." | Add anyway; More options opens |
| no_endpoint | **It started, but didn't answer like an MCP server** | "Something answers on port N, but not at /mcp or /. If its instructions give a different path, set it under More options and test again, or check its instructions (README)." | Add anyway; More options opens |

"Run as web server" switches the form to web server mode (port and path
empty, the diagnosed port as `port_hint`) and tests again. Under Add
server a pass goes straight on to "Adding it", like a green stdio test,
with no extra confirmation, and saves the `transport` the test returned.
The switch belongs to that package: another package name puts the form
back to direct. Log tails stay one click away (Show details, Copy
details).

Only **More options** (collapsed) shows the mode and its fields:
"How it talks to mcpwarp" with "Direct (stdio)" | "Web server (HTTP)",
and for a web server Port ("mcpwarp picks one"; 1–65535) and Path
("mcpwarp finds it"; starts with `/`), checked like the other fields
(`src/lib/transport.ts`). The words stdio, HTTP, transport and PORT
appear nowhere else. The same fields (`ModeFields.svelte`) are in the
"Program on this computer" form.

Deviation from the brief: the brief named this disclosure "Advanced". The
package form already has a collapsed "More options" (program, working
folder), so the fields went there rather than a second disclosure next
to it; the Settings sheet uses the same name.

Settings sheet: a web server shows "Runs as: web server on port 3000"
(or "on a port mcpwarp picks", plus ", at /path" when a path is saved)
above the env rows; a direct server shows its MCP version in the dated form
while its process runs and the version is known (§6, Server row), and
nothing else. The mode, port and path are editable under More options
(which starts open when a direct server's saved MCP version setting isn't
Automatic), and for a direct server (the mode selected there is Direct) the
"MCP version" setting (§0): a segmented control `Automatic` | `v1` | `v2`
(`McpVersionField.svelte`, used by this sheet only, not by the Add forms)
with one hint line that follows the selection:

- Automatic: "mcpwarp uses v1 when the server supports it, so most apps can connect."
- v1: "For apps that use MCP v1 (2025-11-25 and earlier). Apps that use only MCP v2 can't connect."
- v2: "For apps that use MCP v2 (2026-07-28). Apps that use only MCP v1 can't connect."

Its words live in `src/lib/words.ts` (`MCP_VERSION_SETTING`). Save is one
call, `server_set_env(name, env, renames?, transport?, mcp_version?)`, so
env changes, a mode change and a new MCP version together restart the child
once ("Saving restarts the server." in the footer). The server row is
unchanged apart from its usual state words.

### Commands

- `package_test(test_id, spec)`: `spec.transport?` (default stdio) and
  `spec.port_hint?`.
- `server_add(name, target)`: package and stdio targets take
  `transport?`; an empty path means "find it".
- `server_set_env(name, env, renames?, transport?, mcp_version?)`:
  `transport` (optional) sets the mode and `mcp_version` (optional) the MCP
  version setting in the same save (there is no `server_update`); any mix
  of changes restarts the child once, undone if the config save fails. Ignored when unchanged. A server that had failed
  on its old settings (a bad transport from disk) gets a fresh start and
  is registered.

### Security

The child listens without auth on a port of its own choosing, reachable
by any local process (and, if the package binds all interfaces rather
than loopback, by the network), exactly as when the user runs it by hand.
mcpwarp only ever connects to it over loopback, and only while it is
ours: the route is down whenever the child isn't up (see "While a web
server child is down"), and a fixed port another program holds is refused
before anything starts. The public path is unchanged: the relay still
matches the exact `Host` of a registered URL, and the tunnel URL is the
only way in from outside. No `Origin` check is added, consistent with the
bridge's documented decision. `HOST` is not set for the child (many
packages read it for other things).

### Testing

| Test | What |
|---|---|
| `processes::web::tests::*` | `http_chatter` (moved), `announced_port` (serving lines only), free/taken ports including a squatter on `0.0.0.0`, readiness on the port, the hint, an announced port, a foreign port ignored, the wait bounded. |
| `processes::tests::a_web_server_child_gets_a_port_and_keeps_it_across_restarts` | `PORT` in the env, `Down` until it answers, a restart keeps the port and URL, a fixed port is used as given, targets cleared on stop and shutdown. |
| `…::a_web_server_childs_own_port_and_path_are_found_and_published` | a child that ignores `PORT` and serves `/`: found and published. |
| `…::a_web_server_with_no_mcp_endpoint_fails_naming_the_port` | the gave-up message, the route down; a user path works. |
| `…::a_web_server_that_never_listens_is_restarted_then_given_up_on` | readiness timeout → backoff → crash-loop cap, with the not-ready words, counted quick whatever the uptime. |
| `…::a_plain_web_page_is_no_endpoint_not_a_server` | 200 HTML at `/` is `no_endpoint` in the test and never Running as a server. |
| `…::a_fixed_port_another_program_holds_is_an_error_not_the_server` | a squatter on `0.0.0.0`: "Port N is in use…", nothing launched; `port_in_use` in the test. |
| `…::a_hint_another_program_holds_is_not_taken_for_the_server` | a hint already listening before the start is ignored. |
| `…::a_web_server_test_can_be_cancelled_at_every_step` | cancelled before the start, while waiting for the port, during discovery. |
| `…::a_replaced_fixed_port_child_waits_for_its_predecessor` | a settings change on a fixed port shows no fake restart. |
| `…::web_children_have_a_pidfile_until_they_stop` (Unix, real processes) | pidfiles for a web server child and a web test child, gone after. |
| `…::the_test_step_runs_a_web_server_package` | phases in order, `transport` with the found path and no port. |
| `…::looks_like_http_then_testing_it_as_a_web_server_works` | the LooksLikeHttp → web server re-test path, `port_hint`, the program's own port kept. |
| `…::a_web_server_test_says_when_nothing_listens_or_answers` | `not_listening`, `no_endpoint`. |
| `engine::tests::a_web_server_childs_route_follows_it_across_a_restart` | route following and the 503 while down (above). |
| `engine::tests::fixing_a_bad_transport_starts_the_server` | a server failed on a bad transport from disk starts and registers once fixed. |
| `relay::tests::down_is_503_with_retry_after_and_never_reaches_the_target` | a down route answers 503 + `Retry-After` and never connects. |
| `stdio-bridge` `tests/process.rs::a_web_child_serves_its_own_port_and_stops` | `start_web` with the real `fake-mcp --http` on `$PORT`, output as events, stop closes the port. |

The fakes: `FakeLauncher::launch_web` (in-process: `Act::Mcp` serves `/mcp`
on `PORT`; `Act::Web{path, port}` serves elsewhere and announces it;
`Act::Hang` accepts and never answers; `Act::Html` is a plain web page; as a
stdio launch `Act::Web` only says it listens and never answers, which is
how `looks_like_http` is produced), built on
`stdio_bridge::testing::serve_http` (any handler on a plain loopback
port; a `Bridge` over `FakeServer::pipe` behind it). `fake-mcp --http`
serves `/mcp` on `$PORT` (else any free port) and prints
`fake-mcp listening on http://127.0.0.1:<port>/mcp`.
The gated network test (`tests/packages.rs`) has no HTTP-mode package: no
small, reliable public one was found to pin.
