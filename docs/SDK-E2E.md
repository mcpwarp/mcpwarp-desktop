# Real-SDK end-to-end results

What the stdio bridge (`crates/stdio-bridge`) and the endpoint probe
(`crates/mcpwarp-core/src/probe.rs`) do in front of real MCP SDK servers and
clients, as opposed to the fake children in `stdio-bridge/src/pipe/tests.rs`.
Observed on 2026-11-18, macOS 27.2.1 arm64, bundled Node.js 24.21.0 and uv
0.12.19 (uv's managed CPython 3.13.15). Each server process has one MCP
version: the bridge's probe is the child's first line, and the child's answer
decides, unless the server's MCP version is set (the O cases), when the
bridge sends no probe and the setting decides.
"Not re-run" marks what comes from reading SDK sources and was not observed
by this test or by a raw-stdio check in the same session.

## Run it

```sh
pnpm runtimes
MCPWARP_SDK_E2E=1 cargo test -p mcpwarp-core --test sdk_e2e -- --nocapture
```

Without `MCPWARP_SDK_E2E=1` the test prints `skipped` and returns, so
`cargo test --workspace` is unaffected. It needs the network (npm and PyPI,
default client settings), `pnpm runtimes` (or `MCPWARP_RUNTIMES_DIR`), and no
`HTTP_PROXY`-style variables (`probe_http` honours system proxies; the test
warns if one is set; the client processes get `NO_PROXY=127.0.0.1,localhost`
so their loopback traffic never goes through one). Everything installs into
a temp dir; the install steps download from npm and PyPI, and `uv venv
--managed-python` downloads CPython from python-build-standalone on GitHub.
One run on one macOS machine took 19.7 s in all, 7.5 s of it installing (the
run before it: 19.9 s, 7.8 s of it installing). CI runs it nightly and on a manual
run with `sdk_e2e: true`, next to the packages test, on all three OSes, with
a 15 minute step timeout. Its `if:` also needs the
runtimes staging step to have succeeded and, on Windows, the spaced-profile
step: the test loads the staged runtimes, and without that step the
`USERPROFILE`, `HOME` and `TMP` exports would be empty.

Files:

- `crates/mcpwarp-core/tests/sdk_e2e.rs`: the test.
- `crates/mcpwarp-core/tests/sdk_e2e/`: `ts-v1/` and `ts-v2/` (`package.json`
  with exact versions plus `package-lock.json`, installed with `npm ci
  --ignore-scripts`), `py-v1/` and `py-v2/` (`requirements.txt` compiled with
  `uv pip compile --universal --generate-hashes --no-annotate --no-header`,
  all versions pinned, installed with `--require-hashes`), the servers
  (`ts-v1-server.mjs`, `ts-v2-server.mjs`, `py-server.py`,
  `ts-v2-http-server.mjs`), the clients (`ts-client.mjs`, `py-client.py`) and
  `stdin-tap.mjs`.

How it works: each case binds its own `Endpoint` and starts a
`StdioServer` whose program is `node stdin-tap.mjs LOG -- <server>`. The tap
copies stdin to the server and appends every line to `LOG`; stdout and stderr
pass straight through. The tap exits 0 when the child exits 0 and non-zero when the
child dies by a signal. With `--hold-until initialize` (the S cases) the
server gets nothing until a line arrives that parses as a JSON-RPC message
whose `method` is `initialize`; then everything held, in order (that
`initialize` and, if it came, stdin's end included), and the rest as it comes.
`LOG` still records each line as it arrives. Before its first step a case waits (up to 60 s, a clear
failure on timeout) for the `e2e-... ready` line that every fixture server
prints on stderr: the core probe gives `server/discover` only 3 s, so a slow
cold start would make it fall back to `initialize` and measure the cold start
instead of the bridge. The Python server prints it after its imports and tool
registration, just before `mcp.run("stdio")`, not after it. Clients are
separate processes (Node or Python) given `endpoint.url()` as is (a
`localhost` URL would be a 403). Each gives up on its own after 60 s
(`ts-client.mjs` exits 3; the `asyncio.wait_for` in `py-client.py` raises), and
the test kills any still running at 90 s (`kill_on_drop`). A bridge probe is
a tapped `server/discover` whose `clientInfo.name` is `mcpwarp-stdio-bridge`;
a client's own forwarded discover has another name. The bridge's own
`notifications/cancelled`, written when a client's listen closes, carries the
same 2026 metadata and both SDKs accept it without logging; it is the only
cancellation the child sees in P3 and P6. Cases run side by side;
the bridge stops each child with `StdioServer::stop` (stdin EOF, then
signals; the EOF grace is 8 s and the outer stop timeout 20 s, because on
Windows there is no SIGTERM step, the job is terminated and the exit shows as
1), and the test asserts every stop ended in exit code 0, which shows EOF
reached the server through the tap (a signalled stop gives the tap a non-zero
code). A case whose tap log is missing or empty fails. Spawned processes are
all `kill_on_drop` or inside the bridge's process group. Observed once, with a
local change that is not in the committed test: a run where every case was
forced to time out left no process behind.

## Versions

| Package | Version | Speaks |
|---|---|---|
| `@modelcontextprotocol/sdk` (TS v1) | 1.32.2 | 2025 |
| `@modelcontextprotocol/server`, `client` (TS v2) | 2.4.0 | 2026-07-28 and 2025 |
| `@modelcontextprotocol/node` | 2.1.2 | HTTP adapter, used only for the direct-probe server |
| `mcp` (Python v1) | 1.30.0 | 2025 |
| `mcp` (Python v2) | 2.3.0 | 2026-07-28 and 2025 |

Observed: the TS v1 and Python v1 servers answer a 2025 `initialize` and
refuse 2026 envelopes; the v2 servers and clients negotiated 2026-07-28 where
the other side allowed it. That TS v1 contains no `server/discover` or
`2026-07-28` at all is from reading its source (not re-run).

Servers (each has `echo`, `progress` with `notifications/progress`, and
`poke` except TS v1):

| Id | Server |
|---|---|
| ts1 | TS v1 `McpServer` + `StdioServerTransport` |
| py1 | Python 1.30 `FastMCP` |
| ts2 | TS v2 `serveStdio`, `legacy: 'serve'` |
| ts2x | TS v2 `serveStdio`, `legacy: 'reject'` (2026 only) |
| py2 | Python 2.3 `MCPServer` |

Clients:

| Id | Client |
|---|---|
| c1 | TS v1 `Client`, 2025 only |
| c2a | TS v2 `Client`, `versionNegotiation: {mode: 'auto'}` |
| c2p | TS v2 `Client`, pinned to 2026-07-28 |
| c2l | TS v2 `Client`, default mode (`legacy`: plain `initialize`) |
| cpy | Python 2 `Client(url)`, default `mode="auto"` |

The TS v2 default being `legacy` (no probe) is from reading its source;
c2l's behaviour (P12) matches it.

## Matrix through the bridge

Each row is a fresh bridge and child, clients run in the listed order. The
bridge writes its `server/discover` as the child's first line before any client
can reach it, and the answer gives the process one MCP version (v2 for ts2,
ts2x and py2; v1 for ts1 and py1) whatever order clients arrive in: a
2025-only client (c1, and c2l, which sends a plain `initialize`) is refused by
the bridge itself on v2, and a 2026 client falls back on v1. "Probes" is the
number of `server/discover` lines from the bridge the child received, from the
tap (always 1). Statuses are what the client saw. Identical in the two runs
except timings and, for c1, whether its GET stream or `tools/list` goes out
first.

Asserted by the test in every case: the child exits with code 0 on stop, the
tap log exists and is not empty and its first line is the bridge's
`server/discover` (in the O cases: no bridge `server/discover` at all), and
the TS clients' logs hold no -32020 or 5xx. Wherever a 2025 client is refused
by the bridge, the note about it is asserted too: on a server whose answer
made it MCP v2 it ends "If the server also supports v1, set its MCP version
to v1 in Settings.", on one set to v2 it ends at the protocol. The table
below names, per case, what is asserted (stable properties of our bridge and
probe); anything else in a row is observed and not asserted.

| # | Server | Clients | Observed |
|---|---|---|---|
| P2 | py1 | c2a, c2a, c1 | Both c2a fell back (each: `discover` 400 from the bridge, then `initialize` 200, 2025-11-25, progress 3/3), c1 works. Asserted: all three clients worked, both c2a fell back, exactly 1 bridge probe, 0 client discovers. Observed, not asserted: the child's stdin shows one `server/discover` (the bridge's) and no other, so the second c2a's discover was refused by the bridge and written nowhere, and one `initialize` for the three clients; the note "The server speaks MCP v1 (protocol 2025-11-25 and earlier)." |
| P3 | ts2x | c2a + listen, c1 | c2a: `discover` 200, `tools/list`, `tools/call` (progress 3/3), `subscriptions/listen` 200, honored `{toolsListChanged: true}`, `list_changed` arrived after `poke`, closed `local` with `notifications/cancelled` 202; no session header on any request; `Mcp-Method`, `Mcp-Name` and `MCP-Protocol-Version: 2026-07-28` on the `tools/call` requests; no `initialize`. c1: `initialize` 400, the bridge's own -32022 "This server speaks MCP v2 (protocol 2026-07-28) and does not accept the older MCP v1 initialize handshake." with `data` `{"supported":["2026-07-28"],"requested":"2025-11-25"}`, v1 error text "Streamable HTTP error: Error POSTing to endpoint: {...}" with that body in it, no session; the child never saw it. Asserted: c2a (`modern_stateless`) worked, negotiated 2026-07-28, sent no `initialize`, got 200 on at least one `server/discover` and on all of them, and no request carried a session; the `tools/call` requests carried `Mcp-Method: tools/call`, an `Mcp-Name` and `MCP-Protocol-Version: 2026-07-28`; listen honored `toolsListChanged`, `list_changed` arrived, and the `subscriptions/listen` POST got 200; c1 failed with an error naming 2026-07-28 and sent at least one `initialize` POST and all of them got 400 (`readable`), each with the bridge's -32022 text in the body, and the child's stdin shows no `initialize`; the child's stdin shows exactly one `notifications/cancelled` from the bridge (carrying its clientInfo, so enveloped) and none without metadata. Observed, not asserted: `tools/list`, the `notifications/cancelled` 202, the exact error texts, 1 probe plus the client's own discover forwarded, the notes "The server speaks MCP v2 (protocol 2026-07-28)." and `The client "e2e-client-v1" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28). If the server also supports v1, set its MCP version to v1 in Settings.` (its ending asserted). |
| P6 | py2 | c2a + listen, c1 | c2a works on 2026-07-28 including listen. c1 refused by the bridge as in P3. Asserted: c2a `modern_stateless`, c1 refused by the bridge, and the child's stdin shows exactly one `notifications/cancelled` from the bridge (carrying its clientInfo, so enveloped) and none without metadata. |
| P8 | ts1 | cpy | Works, progress 3/3. The Python client has no HTTP log, so the tap stands in. Asserted: cpy worked, the child saw `initialize` (it fell back), exactly 1 bridge probe, 0 client discovers. |
| P9 | ts2x | cpy | Works on 2026, progress 3/3. Asserted: cpy worked and the child saw no `initialize`. Observed, not asserted: it saw the client's own discover. |
| P10 | ts2x | c2p | Works on 2026-07-28, no fallback. Asserted: `modern_stateless`, as for c2a in P3 (worked, negotiated 2026-07-28, no `initialize`, `server/discover` 200 at least once and always, no session). |
| P12 | ts2x | c2l | `initialize` 400, the bridge's -32022 naming `2026-07-28`; error text "Error POSTing to endpoint: {...}" includes it. The child's stdin shows only the bridge's probe. Asserted: refused by the bridge (`readable`: non-zero exit, error text names 2026-07-28, at least one `initialize` POST and all of them 400; the bridge's -32022 text in the body; no `initialize` at the child). |
| P13 | py1 | c2a, then 2 s of rest, 5 times | Every client works (fell back each time: `discover` 400 from the bridge, then `initialize` 200, 2025-11-25, progress 3/3). Soak of the final verdict: the child's stdin shows one `server/discover` (the bridge's), one `initialize`, and `tools/list` and `tools/call` five times each; the bridge logged the note "The server speaks MCP v1 (protocol 2025-11-25 and earlier)." once. Asserted: every client works, 0 client discovers, exactly 1 bridge probe (a bridge that kept asking would show more). |

### Arrival order

Cases `M-<server>-<first>-<second>`: on each of ts1, py1, ts2 and py2, both
orders of (c1, c2a), (c1, c2p) and (c2a, c2p), each on a fresh child, 24 in
all. The test derives each client's expected outcome from the MCP version
its server is served as and the client kind alone (`expected`) and checks
the client against it in both orders, so a client whose outcome depended on
who came first would fail one of the two. Cases run their clients one after
another, so the matrix covers sequential arrival; several requests in flight
before the verdict are covered by the bridge's unit tests
(`on_a_v2_verdict_the_waiting_initialize_is_refused_and_only_the_waiting_2026_request_reaches_the_child`
and
`on_a_v1_verdict_the_waiting_2026_request_is_refused_and_only_the_waiting_initialize_reaches_the_child`
in `pipe/tests.rs`, a 2025 `initialize` and a 2026 request both waiting for
the probe's answer).
In every cell of both runs each client got the outcome below, first or
second:

| Server | c1 | c2a | c2p |
|---|---|---|---|
| ts1, py1 (MCP v1) | Works: `initialize` 200, `notifications/initialized` 202, GET 200, `tools/list` 200, `tools/call` 200, 2025-11-25, progress 3/3. | Falls back: `server/discover` 400 (json, -32600 "This server speaks MCP v1 (protocol 2025-11-25 and earlier) and does not accept MCP v2 requests.", written by the bridge), then the same as c1, 2025-11-25, progress 3/3. | Fails, exit 1: `server/discover` 400 from the bridge, then `Version negotiation failed: the server did not offer pinned protocol version 2026-07-28 via server/discover (no fallback in pin mode)`; no `initialize`. |
| ts2, py2 (MCP v2) | Refused by the bridge, exit 1: `initialize` 400, the bridge's -32022 "This server speaks MCP v2 (protocol 2026-07-28) and does not accept the older MCP v1 initialize handshake." with `data` `{"supported":["2026-07-28"],"requested":"2025-11-25"}`. | `server/discover` 200, `tools/list` 200, `tools/call` 200, 2026-07-28, progress 3/3, no session. | The same as c2a. |

The child's stdin in every cell: the bridge's `server/discover` first. On MCP
v1, one `initialize` and one `notifications/initialized` however many clients
connected, then `tools/list` and `tools/call` once per client that works, and
no client discover. On MCP v2, one forwarded `server/discover`, `tools/list`
and `tools/call` per 2026 client, and no `initialize`. Notes: "The server
speaks MCP v1 (protocol 2025-11-25 and earlier)." on ts1 and py1; "The server
speaks MCP v2 (protocol 2026-07-28)." on ts2 and py2, followed by `The client
"e2e-client-v1" uses MCP v1 and was refused: this server speaks MCP v2
(protocol 2026-07-28). If the server also supports v1, set its MCP version to
v1 in Settings.` in the cells with c1. ts2 logs `factory era=modern` once.

Asserted per client, by its expected outcome: works (c1 worked); falls back
(worked and fell back, its first HTTP exchange is `server/discover` answered
400, it negotiated a 2025 version); fails (non-zero exit with an error naming
2026-07-28, no `initialize` sent); refused by the bridge (as c1 in P3:
`readable`, the bridge's -32022 text, no `initialize` at the child, the
note's ending);
2026-07-28 (`modern_stateless`, as c2a in P3). Per case: exactly 1 bridge
probe, and on ts1 and py1 0 client discovers. Observed, not asserted: the
error and note texts, the child's stdin beyond these counts.

### Slow start

The tap holds the child's stdin until c1's `initialize` arrives
(`--hold-until initialize`) and the bridge's `probe_timeout` is 1 s. The
bridge writes no `initialize` before its probe's deadline, so the deadline
always passes before the child has read anything, however fast or slow the
runner; c1 connects first, then c2a. That a request arriving after the
deadline is forwarded (or, for a 2026 one, refused) at once, without waiting
again, is pinned by the unit tests
`an_initialize_after_the_deadline_of_a_silent_child_is_forwarded_at_once` and
`a_2026_request_after_the_deadline_of_a_silent_child_gets_the_v1_400_at_once`.

| # | Server | Clients | Observed |
|---|---|---|---|
| S-ts2 | ts2 | c1, c2a | The note "No answer from the server within 1 s; serving it as MCP v1 until it answers." c1's `initialize` is forwarded and the tap releases it right behind the probe (the child's stdin: the bridge's `server/discover`, then `initialize`). The child answers the probe as 2026 and serves the `initialize` as 2025 (child log: `factory era=modern`, then `factory era=legacy`): c1 works on 2025-11-25 (`initialize` 200, `notifications/initialized` 202, GET 200, `tools/list` 200, `tools/call` 200, progress 3/3), the server stays MCP v1, and the bridge logs the notes "The server speaks MCP v1 (protocol 2025-11-25 and earlier).", then "The server said it speaks MCP v2 (protocol 2026-07-28) after an MCP v1 client had connected; it stays MCP v1 until it restarts." The run does not show whether the late answer reached the bridge before or after the `initialize`'s reply; both orders give those two notes, in that order. c2a then falls back: `server/discover` 400 from the bridge (-32600 as in the arrival-order matrix), `initialize` 200, 2025-11-25, progress 3/3. The child's stdin: the bridge's `server/discover`, one `initialize`, one `notifications/initialized`, `tools/list` and `tools/call` twice each, no client discover. Asserted: c1 worked on a 2025 version; c2a fell back (as on ts1 in the matrix); exactly 1 bridge probe, 0 client discovers; the notes are exactly the timeout note, the speaks-MCP-v1 note and the stays-MCP-v1 note, in that order. Observed, not asserted: the factory lines. |
| S-py2 | py2 | c1, c2a | The same timeout note. c1's `initialize` is forwarded; Python 2.x, pinned to 2026-07-28 by the probe it read first, refuses it, and c1 gets the child's own -32022 as a 400: `{"jsonrpc":"2.0","id":0,"error":{"code":-32022,"message":"connection is serving the 2026-07-28 protocol; the initialize handshake is not accepted","data":{"supported":["2026-07-28"],"requested":"2025-11-25"}}}`, exit 1. The bridge turns MCP v2 with the note "The server answered late; it speaks MCP v2 (protocol 2026-07-28)." Which of the probe's answer and the `initialize` error the child writes first is its own; with the error first the note is "The server speaks MCP v2 (protocol 2026-07-28).", and either gives MCP v2. c2a then works on 2026-07-28 (`server/discover` 200, `tools/list` 200, `tools/call` 200, progress 3/3, no session). The child's stdin: the bridge's `server/discover`, the `initialize`, then c2a's `server/discover`, `tools/list`, `tools/call`. Asserted: c1 failed and each of its `initialize` POSTs got a 400 whose body has -32022 and not the bridge's "This server speaks" text (so it came from the child); c2a `modern_stateless`; exactly 1 bridge probe; exactly two notes, the timeout note first and then the answered-late note or the speaks-MCP-v2 note. Observed, not asserted: the child's error text. |

### MCP version set

The bridge is made with `BridgeConfig::mcp_version` set to `V1` or `V2`, as a
server's "MCP version" setting does: it sends no `server/discover`, arms no
deadline, and reports the set version at once. "Versions" is every
`BridgeEvent::McpVersion` the bridge reported, in order.

| # | Server | Clients | Observed |
|---|---|---|---|
| O-ts2-v1 | ts2, set to v1 | c2a, c1 | c2a falls back: `server/discover` 400 from the bridge (-32600 "This server speaks MCP v1 (protocol 2025-11-25 and earlier) and does not accept MCP v2 requests."), then `initialize` 200, `notifications/initialized` 202, GET 200, `tools/list` 200, `tools/call` 200, 2025-11-25, progress 3/3. c1 works the same way on 2025-11-25. The child's stdin: `initialize` x1, `notifications/initialized` x1, `tools/list` x2, `tools/call` x2, and no `server/discover` of anyone's, so c2a's `initialize` was its first line and locked it to 2025 (child log: `factory era=legacy`). Versions `[V1]`, no notes. Asserted: 0 bridge probes; c2a fell back; c1 worked on a 2025 version; 0 client discovers; versions exactly `[V1]`. |
| O-py2-v1 | py2, set to v1 | c2a, c1 | The same as O-ts2-v1, line for line, without a factory line: Python 2.x locked to 2025 on the plain `initialize` it read first. Asserted: as O-ts2-v1. |
| O-ts2x-v1 | ts2x, set to v1 | c1, c2a | c1's `initialize` reaches the child, which refuses it; c1 gets that as a 400, exit 1: `{"jsonrpc":"2.0","id":0,"error":{"code":-32022,"message":"Unsupported protocol version: 2025-11-25","data":{"supported":["2026-07-28"],"requested":"2025-11-25"}}}`. The bridge reports `NotV1` and stays MCP v1: c2a's `server/discover` gets the bridge's v1 400, its `initialize` is forwarded and refused by the child with the same error, exit 1. The child's stdin: `initialize` x2, nothing else; child log, twice: `onerror: Rejected 2025-era request on a modern-only stdio connection (modern-only-missing-envelope): Unsupported protocol version: 2025-11-25`. Versions `[V1, NotV1]`; one note: "This server is set to MCP v1, but it does not speak it: it accepts only MCP v2 (protocol 2026-07-28). Set its MCP version to Automatic in Settings." Asserted: 0 bridge probes; both clients failed and every `initialize` POST got a 400 whose body names 2026-07-28 and is not the bridge's "This server speaks" text; c2a's first exchange is a `server/discover` 400; 0 client discovers; versions exactly `[V1, NotV1]`; notes exactly that one. |
| O-ts2-v2 | ts2, set to v2 | c1, c2a | c1 refused by the bridge: `initialize` 400, -32022 "This server speaks MCP v2 (protocol 2026-07-28) and does not accept the older MCP v1 initialize handshake." with `data` `{"supported":["2026-07-28"],"requested":"2025-11-25"}`, exit 1; the note `The client "e2e-client-v1" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28).` c2a: `server/discover` 200 (forwarded, the child's first line), `tools/list` 200, `tools/call` 200, 2026-07-28, progress 3/3, no session. The child's stdin: `server/discover` x1 (c2a's), `tools/list` x1, `tools/call` x1; child log `factory era=modern`. Versions `[V2]`. Asserted: 0 bridge probes; c1 refused by the bridge, every refusal naming exactly `"supported":["2026-07-28"]`, the note without the Settings sentence; c2a `modern_stateless`; at least 1 client discover; versions exactly `[V2]`; no not-speaking-v2 note. |
| O-py2-v2 | py2, set to v2 | c1, c2a | The same as O-ts2-v2, without a factory line. Asserted: as O-ts2-v2. |
| O-ts1-v2 | ts1, set to v2 | c2a, c2a | Each c2a: `server/discover` forwarded, the child's own `{"jsonrpc":"2.0","id":"server-discover-probe-1","error":{"code":-32601,"message":"Method not found"}}` as a 404; it falls back to `initialize`, which the bridge refuses (400, -32022 naming `2026-07-28`); exit 1. The child's stdin: `server/discover` x2, nothing else. One note: "This server is set to MCP v2 (protocol 2026-07-28), but it does not speak it. Set its MCP version to Automatic in Settings."; the refusals after it are not noted. Versions `[V2]`. Asserted: 0 bridge probes; no client worked; at least one client discover per client, each answered 404 with the child's -32601; no `initialize` at the child; notes exactly that one; versions exactly `[V2]`. Observed, not asserted: the fallback. |

Never in any run: a -32020 or "Missing ... clientCapabilities" response, a 5xx,
or a child that needed a signal to stop. The TS v2 client turns a -32020 on
its probe into a silent fallback, so the test scans every logged body and
error text of the TS clients for it (they log bodies of responses with status
400 and up) and their statuses for a 5xx. The Python client logs no HTTP
traffic, so this scan does not cover it; P8 and P9 are checked from the tap
instead. The claim about the classifier is from reading the SDK source (not
re-run: no -32020 was injected).

Order does not decide. The ts2 and py2 children serve whichever era sends
their first claim for the whole life of the process, and through the bridge
every claim they see is a 2026 one: the bridge's own `server/discover` comes
first (it pins py2), and only enveloped requests follow it (the first pins
ts2). So they are MCP v2 and a 2025-only client is refused by the bridge in P3,
P6, P12 and the ts2 and py2 cells of the arrival-order matrix, whether it comes
before or after a 2026 client. Only a child that answers after the probe's
deadline can be sent an `initialize`, and then the child decides (S-ts2,
S-py2). Raw stdio checks made while this harness was written (not through the
bridge, not re-run since unless a case is named) show why a child cannot be
left to decide for itself:

- py2 first request `server/discover` (what the bridge's probe sends) gets a
  2026 result; a later `initialize` gets -32022 "connection is serving the
  2026-07-28 protocol; the initialize handshake is not accepted" (also through
  the bridge, in S-py2).
- py2 after `initialize`: a `server/discover` gets **-32600** "this connection
  serves the handshake protocol era; requests carrying the 2026-07-28 envelope
  are not accepted on it".
- ts2 after `initialize` (legacy pinned): `server/discover` gets **-32601**
  "Method not found".
- ts1: `server/discover` fresh gets -32601; py1: -32602 "Invalid request
  parameters" (with a pydantic warning of tens of lines on stderr per request).

## Probe (`probe_http`, `probe_tools`)

Through a fresh bridge each, then the same after a 2025 client:

| Server | `probe_http` | `probe_tools` |
|---|---|---|
| ts1 | Ok `e2e-ts-v1` 1.0.0, 2025-06-18 | Ok [echo, progress] |
| py1 | Ok `e2e-py-v1` 1.30.0, 2025-06-18 | Ok [echo, progress, poke] |
| ts2 | Ok `e2e-ts-v2` 2.0.0, 2026-07-28 | Ok [echo, progress, poke] |
| ts2x | Ok `e2e-ts-v2` 2.0.0, 2026-07-28 | Ok, same tools |
| py2 | Ok `e2e-py-v2`, version `""`, 2026-07-28 | Ok, same tools |
| ts2 after c1 (refused by the bridge) | Ok, 2026-07-28 | Ok |
| py2 after c1 (refused by the bridge) | Ok, version `""`, 2026-07-28 | Ok |
| TS v2 `createMcpHandler`, `legacy: 'stateless'` and `'reject'`, direct | Ok `e2e-ts-v2-http`, 2026-07-28 | Ok [echo] |

Asserted: all of these are Ok with the right name, the right tools, a 2025
protocol for the 2025-only servers and 2026-07-28 for the 2026-capable ones
(also after c1) and the direct servers. Probe calls took from 3 ms to 141 ms in
the latest run, with the harness waiting for the child's ready line first; the
first call to a fresh child is the slowest. Runs on one macOS machine; figures
elsewhere will differ.

In the Q cases every child's first request is the bridge's own probe, so
what a probe sees does not depend on who came first.
`processes/package_test.rs` binds its own endpoint and child (`Endpoint::bind`,
line 334).

## Differences from the fakes

- The real 2.x SDKs serve one era for the life of the process, decided by
  their first request. No fake models that: `FakeEra::Modern` is a child that
  has been asked `server/discover` first, as the bridge always does. It serves
  2026-07-28 and rejects a 2025 `initialize` with -32022 and `data`
  `supported` and `requested`, as Python 2.x does. The unit tests in
  `pipe/tests.rs` and `tests/process.rs` run the bridge against it as a 2026
  child. Observed per SDK:
  - TS v2 `serveStdio`: `server/discover` does not pin; the first other request
    does (an enveloped request: 2026, `initialize`: 2025). Behind the bridge,
    once the probe is answered, nothing but enveloped requests follows it, so
    it serves 2026 (`factory era=modern` in P3, P9, P10, P12 and the ts2
    cells of the arrival-order matrix). A child that answers after the
    deadline gets c1's `initialize` right behind the probe and serves 2025
    (S-ts2: `factory era=modern`, then `factory era=legacy`).
  - Python 2.x: the first request of any kind pins, including the bridge's
    own probe, which is always first.
- A 2025 client on a child that answered the probe as MCP v2 gets the
  bridge's own -32022 as a 400, readable and naming `2026-07-28` (P3, P6,
  P12, the ts2 and py2 cells of the arrival-order matrix), never the child's.
  Only a child still unanswered at the deadline is sent an `initialize`, and
  a 2026 child's own -32022 then reaches the client (S-py2).
- Python 2.x pinned to 2025 answers the bridge's probe with -32600. TS v2
  pinned to 2025 answers -32601, TS v1 -32601 and py1 -32602. The two v1
  servers and their notes are seen here (P2, P8, P13, the ts1 and py1 cells
  of the arrival-order matrix); the pinned v2
  answers were seen in raw stdio and cannot occur behind the bridge, which
  asks first. The bridge settles any non-modern answer as MCP v1
  for good, whatever the error code.
- The 400 that an MCP v1 child produces for a 2026 client's `server/discover`
  is written by the bridge (the child never sees the client's discover; the
  tap shows 0 client discovers in P2, P8, P13, S-ts2 and the ts1 and py1
  cells of the arrival-order matrix, all asserted). For 2026 children the
  client's discover is forwarded (one per 2026 client: 1 in P3, P6, P9, P10,
  S-py2 and the c1 cells on ts2 and py2, 2 in their (c2a, c2p) cells; not
  asserted).
- The TS v2 client in `auto` mode falls back to `initialize` on the bridge's
  400 with -32600 (P2, P13, S-ts2, O-ts2-v1, O-py2-v1, O-ts2x-v1, c2a on ts1
  and py1 in the arrival-order matrix) and on a child's own 404 with -32601
  (O-ts1-v2). From its source it does so for any
  4xx except auth ones and -32022 with a mutual modern version (not re-run
  beyond those two cases).
- No fake models a dual server that locks to 2025 on a first plain
  `initialize` (TS v2 `serveStdio` with `legacy: 'serve'`, Python 2.x): under
  the v1 setting the bridge only forwards that `initialize` and passes the
  reply on, so the unit test scripts the child's reply by hand, and O-ts2-v1
  and O-py2-v1 show the real lock.
- Python 2.x `MCPServer` has an empty `serverInfo.version` when the fixture
  gives none; the probe reports `Some("")`.
- `stdin-tap.mjs` is a Node tap that copies stdin to the server, so stdin EOF
  reaches it (all children exit with code 0 on stop), and writes every line
  to the log.
- The clients log response bodies for statuses of 400 and up, to be able to
  look for -32020.
- Python-client HTTP statuses are not logged (no `httpx` hooks added).

## Bridge or probe bugs

None found.

## Not verified

- Linux and Windows: not run. Design points that should hold but are unproven
  there: the tap and clients use only Node and Python, paths come from
  `Path::join` and `pathToFileURL`, venv Python is `.venv\Scripts\python.exe`
  on Windows, and the stdin-EOF stop through `node` on Windows. The
  `requirements.txt` files are universal (`pywin32` is listed for Windows) but
  only the macOS arm64 install was done (the hashes cover all platforms, so
`--require-hashes` on Linux and Windows is likewise unproven). The CI step uses the spaced
  profile paths like the packages test.
- Not covered: Rust `rmcp` (not used), cancellation of a running `progress`
  call through the bridge, a child restart between two 2026 clients, an
  injected -32020.
