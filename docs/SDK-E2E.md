# Real-SDK end-to-end results

What the stdio bridge (`crates/stdio-bridge`) and the endpoint probe
(`crates/mcpwarp-core/src/probe.rs`) do in front of real MCP SDK servers and
clients, as opposed to the fake children in `stdio-bridge/src/pipe/tests.rs`.
Each server process is served as one MCP version, v1 if it speaks both: the
child's first line is an `initialize` (the first client's, or the bridge's own
when a 2026 client comes first) and its answer decides, unless the server's
MCP version is set (the O cases), when the bridge asks nothing and the setting
decides.

Last run: 2027-01-02, macOS 27.3.1 arm64, bundled Node.js 24.21.0, uv 0.12.19.
Every case passed. What follows was observed in that run unless it says
otherwise; "not re-run" marks what comes from reading SDK sources and was not
observed by this test or by a raw-stdio check.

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
The last run took 17.9 s in all on one macOS machine, 4.3 s of it installing.
CI runs it nightly and on a manual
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
child dies by a signal. With `--hold-ms MS` (the S cases) the server gets
nothing until MS after the first line arrived, then everything held, in order,
and the rest as it comes. `LOG` still records each line as it arrives. Before
its first step a case waits (up to 60 s, a clear
failure on timeout) for the `e2e-... ready` line that every fixture server
prints on stderr: the core probe gives `server/discover` only 3 s, so a slow
cold start would use that up and measure the cold start
instead of the bridge. The Python server prints it after its imports and tool
registration, just before it starts to serve, not after it. Clients are
separate processes (Node or Python) given `endpoint.url()` as is (a
`localhost` URL would be a 403). Each gives up on its own after 60 s
(`ts-client.mjs` exits 3; the `asyncio.wait_for` in `py-client.py` raises), and
the test kills any still running at 90 s (`kill_on_drop`). A bridge probe is
a tapped `server/discover` whose `clientInfo.name` is `mcpwarp-stdio-bridge`;
a client's own forwarded discover has another name. The bridge's own
`initialize` carries the 2026 client's name, so the tap cannot tell it from a
client's; the test counts them together ("`initialize` x1" below is either). The bridge's own
`notifications/cancelled`, written when a client's listen closes, carries the
bridge's 2026 metadata and both SDKs accept it without logging; it is the only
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
except for TS v1 `poke` and `ask`, which sends the client a
`sampling/createMessage`):

| Id | Server |
|---|---|
| ts1 | TS v1 `McpServer` + `StdioServerTransport` |
| py1 | Python 1.30 `FastMCP` |
| ts2 | TS v2 `serveStdio`, `legacy: 'serve'` |
| ts2x | TS v2 `serveStdio`, `legacy: 'reject'` (2026 only) |
| py2 | Python 2.3 `MCPServer` |
| py2x | py2 with every `initialize` turned down by the fixture with -32022 naming `2026-07-28` (2026 only) |

Python 2.x has no 2026-only mode, and its server locks to 2025 on a first
`initialize` whatever a handler then answers, so the py2x fixture answers
`initialize` in front of the SDK.

Clients:

| Id | Client |
|---|---|
| c1 | TS v1 `Client`, 2025 only |
| c1+ask | c1 offering `sampling`, which also calls `ask` |
| c2a | TS v2 `Client`, `versionNegotiation: {mode: 'auto'}` |
| c2p | TS v2 `Client`, pinned to 2026-07-28 |
| c2l | TS v2 `Client`, default mode (`legacy`: plain `initialize`) |
| cpy | Python 2 `Client(url)`, default `mode="auto"` |

The TS v2 default being `legacy` (no probe) is from reading its source;
c2l's behaviour (P12) matches it.

## Matrix through the bridge

Each row is a fresh bridge and child, clients run in the listed order. The
answer to the first `initialize` gives the process one MCP version (v1 for
ts1, py1, ts2 and py2; v2 for ts2x and py2x) whatever order clients arrive in:
a 2026 client falls back on v1, and a 2025-only client (c1, and c2l, which
sends a plain `initialize`) is refused on v2: by the child itself if it comes
first, since its `initialize` is then the question, and by the bridge after
that.

Asserted in every case: the child exits with code 0 on stop, the tap log
exists and is not empty, no bridge `server/discover` reached the child (every
server here answers an `initialize` with its version or the ones it accepts),
and the TS clients' logs hold no -32020 or 5xx. On Automatic also: the child's
first line is an `initialize` and it gets no other.

"Falls back" below means: worked, its first HTTP exchange is `server/discover`
answered 400, and it negotiated a 2025 version. "Modern": worked, negotiated
2026-07-28, sent no `initialize`, got 200 on at least one `server/discover` and
on all of them, and no request carried a session. "Refused by the bridge":
non-zero exit with an error naming 2026-07-28, at least one `initialize` POST
and all of them 400 with the bridge's -32022 "This server speaks MCP v2
(protocol 2026-07-28)..." in the body, and the note `The client "..." uses MCP
v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28).` "Refused
by the child": non-zero exit, every `initialize` POST a 400 whose body names
2026-07-28 and is not the bridge's text.

Each of these held; "Stdin" is every line the child got, "Versions" every
`BridgeEvent::McpVersion` the bridge reported, in order.

| # | Server | Clients | Observed | Stdin | Versions |
|---|---|---|---|---|---|
| P2 | py1 | c2a, c2a, c1 | Both c2a fall back, c1 works, all on 2025-11-25. | `initialize` x1, `notifications/initialized` x1, `tools/list` x3, `tools/call` x3 | `[V1]` |
| P3 | ts2x | c2a + listen, c1 | c2a modern; its `tools/call` requests carry `Mcp-Method: tools/call`, an `Mcp-Name` and `MCP-Protocol-Version: 2026-07-28`; listen honors `toolsListChanged`, `list_changed` arrives after `poke`, and the `subscriptions/listen` POST gets 200. c1 refused by the bridge. | `initialize` x1, `server/discover` x1, `tools/list` x1, `tools/call` x2, `subscriptions/listen` x1, `notifications/cancelled` x1 (the bridge's, carrying its clientInfo, so enveloped) | `[V2]` |
| P6 | py2x | c2a + listen, c1 | c2a modern, c1 refused by the bridge. | As P3. | `[V2]` |
| P8 | ts1 | cpy | Works, progress 3/3. It fell back: the child sees `notifications/initialized` (the Python client has no HTTP log, so the tap stands in). | `initialize` x1, `notifications/initialized` x1, `tools/list` x1, `tools/call` x1 | `[V1]` |
| P9 | ts2x | cpy | Works, progress 3/3. | `initialize` x1, `server/discover` x1, `tools/list` x1, `tools/call` x1 | `[V2]` |
| P10 | ts2x | c2p | Modern. | As P9. | `[V2]` |
| P12 | ts2x | c2l | Refused by the child: -32022 "Unsupported protocol version: 2025-11-25". | `initialize` x1 | `[V2]` |
| P13 | py1 | c2a, then 2 s of rest, 5 times | Every client falls back and works. | `initialize` x1, `notifications/initialized` x1, `tools/list` x5, `tools/call` x5 | `[V1]` |

### Arrival order

Cases `M-<server>-<first>-<second>`: on each of the six servers, both
orders of (c1, c2a), (c1, c2p) and (c2a, c2p), each on a fresh child, 36 in
all. The test derives each client's expected outcome from the MCP version
its server is served as and the client kind alone (`expected`; only who
refuses c1 on v2 depends on the order) and checks the client against it in
both orders, so a client whose outcome depended on who came first would fail
one of the two. They include a client pinned to 2026-07-28 coming first to
each 2026-only server. Cases run their clients one after
another, so the matrix covers sequential arrival; several requests in flight
before the verdict are covered by the bridge's unit tests in `pipe/tests.rs`.
Observed in all 36, in both orders:

| Server | c1 | c2a | c2p |
|---|---|---|---|
| ts1, py1, ts2, py2 (MCP v1) | Works. | Falls back. | Fails, exit 1, with an error naming 2026-07-28 and no `initialize`. |
| ts2x, py2x (MCP v2) | First: refused by the child. Second: refused by the bridge. | Modern. | Modern. |

Versions were `[V1]` and `[V2]` respectively. Also on MCP v1: 0 client
discovers at the child, and exactly one note
`The client "e2e-client-v2" sent an MCP v2 request and was refused: this server
is served as MCP v1 (protocol 2025-11-25 and earlier). If the client cannot
connect with v1 and the server supports v2, set its MCP version to v2 in
Settings.` (c2a and c2p share the name).

In detail, on the MCP v1 servers: c1 gets `initialize` 200, `notifications/initialized` 202, GET 200,
`tools/list` 200, `tools/call` 200 on 2025-11-25; c2a gets `server/discover`
400 (json, -32600 "This server speaks MCP v1 (protocol 2025-11-25 and earlier)
and does not accept MCP v2 requests.", written by the bridge), then the same;
c2p gets that 400 and ends with `Version negotiation failed: the server did not
offer pinned protocol version 2026-07-28 via server/discover (no fallback in
pin mode)`.

### Slow start

The tap holds the child's stdin for 4 s from the first line and the bridge's
`probe_timeout` is 1 s, so the deadline passes before the child has read
anything. c2a comes first: its `server/discover` is refused as on MCP v1, and
its `initialize` waits for the child's late answer to the bridge's own.

| # | Server | Clients | Observed |
|---|---|---|---|
| S-ts2, S-py2 | ts2, py2 | c2a, c1 | c2a falls back, c1 works, both on 2025-11-25; one `initialize` at the child. Versions `[V1]`. Notes, exactly and in this order: "No answer from the server within 1 s; serving it as MCP v1 until it answers.", the refused-client note above, "The server speaks MCP v1 (protocol 2025-11-25 and earlier)." |
| S-ts2x, S-py2x | ts2x, py2x | c2a, c2a | The first is refused by the child, the second is modern; one `initialize` at the child. Versions `[V1, V2]`. Notes: the same first two, then "The server answered late; it speaks MCP v2 (protocol 2026-07-28)." |

### A server request to a later client

c2a comes first, so the `initialize` the server sees is the bridge's, with
c2a's capabilities, which have no `sampling`. Then c1+ask connects, offers
`sampling`, and calls `ask`.

| # | Server | Clients | Observed |
|---|---|---|---|
| R-ts2, R-py2 | ts2, py2 | c2a, c1+ask | c2a falls back; c1 works, its answer to the `sampling/createMessage` gets 202, and the text in it ("e2e-client-v1") comes back as the result of `ask`. |

Observed in raw stdio (2027-01-02), without the bridge: after an `initialize`
with empty capabilities ts2, py2 and py1 all send `sampling/createMessage` from
`ask` and use the answer. Neither SDK checks the `sampling` capability first. A
server that does would refuse here.

### MCP version set

The bridge is made with `BridgeConfig::mcp_version` set to `V1` or `V2`, as a
server's "MCP version" setting does: it asks nothing, arms no
deadline, and reports the set version at once. The note about a refused 2026
client ends at the protocol here, without the Settings sentence.

| # | Server | Clients | Observed |
|---|---|---|---|
| O-ts2-v1 | ts2, set to v1 | c2a, c1 | c2a falls back: `server/discover` 400 from the bridge (-32600 "This server speaks MCP v1 (protocol 2025-11-25 and earlier) and does not accept MCP v2 requests."), then `initialize` 200, `notifications/initialized` 202, GET 200, `tools/list` 200, `tools/call` 200, 2025-11-25, progress 3/3. c1 works the same way on 2025-11-25. The child's stdin: `initialize` x1, `notifications/initialized` x1, `tools/list` x2, `tools/call` x2, and no `server/discover` of anyone's, so c2a's `initialize` was its first line and locked it to 2025 (child log: `factory era=legacy`). Versions `[V1]`. Asserted: c2a fell back; c1 worked on a 2025 version; 0 client discovers; versions exactly `[V1]`. |
| O-py2-v1 | py2, set to v1 | c2a, c1 | The same as O-ts2-v1, line for line, without a factory line: Python 2.x locked to 2025 on the plain `initialize` it read first. Asserted: as O-ts2-v1. |
| O-ts2x-v1 | ts2x, set to v1 | c1, c2a | c1's `initialize` reaches the child, which refuses it; c1 gets that as a 400, exit 1: `{"jsonrpc":"2.0","id":0,"error":{"code":-32022,"message":"Unsupported protocol version: 2025-11-25","data":{"supported":["2026-07-28"],"requested":"2025-11-25"}}}`. The bridge reports `NotV1` and stays MCP v1: c2a's `server/discover` gets the bridge's v1 400, its `initialize` is forwarded and refused by the child with the same error, exit 1. The child's stdin: `initialize` x2, nothing else; child log, twice: `onerror: Rejected 2025-era request on a modern-only stdio connection (modern-only-missing-envelope): Unsupported protocol version: 2025-11-25`. Versions `[V1, NotV1]`. Asserted: both clients refused by the child; c2a's first exchange is a `server/discover` 400; 0 client discovers; versions exactly `[V1, NotV1]`; notes exactly "This server is set to MCP v1, but it does not speak it: it accepts only MCP v2 (protocol 2026-07-28). Set its MCP version to Automatic in Settings.", then the one about c2a. |
| O-ts2-v2 | ts2, set to v2 | c1, c2a | c1 refused by the bridge: `initialize` 400, -32022 "This server speaks MCP v2 (protocol 2026-07-28) and does not accept the older MCP v1 initialize handshake." with `data` `{"supported":["2026-07-28"],"requested":"2025-11-25"}`, exit 1; the note `The client "e2e-client-v1" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28).` c2a: `server/discover` 200 (forwarded, the child's first line), `tools/list` 200, `tools/call` 200, 2026-07-28, progress 3/3, no session. The child's stdin: `server/discover` x1 (c2a's), `tools/list` x1, `tools/call` x1; child log `factory era=modern`. Versions `[V2]`. Asserted: c1 refused by the bridge, every refusal naming exactly `"supported":["2026-07-28"]`; no `initialize` at the child; c2a modern; at least 1 client discover; versions exactly `[V2]`; no not-speaking-v2 note. |
| O-py2-v2 | py2, set to v2 | c1, c2a | The same as O-ts2-v2, without a factory line. Asserted: as O-ts2-v2. |
| O-ts1-v2 | ts1, set to v2 | c2a, c2a | Each c2a: `server/discover` forwarded, the child's own `{"jsonrpc":"2.0","id":"server-discover-probe-1","error":{"code":-32601,"message":"Method not found"}}` as a 404; it falls back to `initialize`, which the bridge refuses (400, -32022 naming `2026-07-28`); exit 1. The child's stdin: `server/discover` x2, nothing else. One note: "This server is set to MCP v2 (protocol 2026-07-28), but it does not speak it. Set its MCP version to Automatic in Settings."; the refusals after it are not noted. Versions `[V2]`. Asserted: no client worked; at least one client discover per client, each answered 404 with the child's -32601; no `initialize` at the child; notes exactly that one; versions exactly `[V2]`. Observed, not asserted: the fallback. |

Never in any run: a -32020 or "Missing ... clientCapabilities" response, a 5xx,
or a child that needed a signal to stop. The TS v2 client turns a -32020 on
its probe into a silent fallback, so the test scans every logged body and
error text of the TS clients for it (they log bodies of responses with status
400 and up) and their statuses for a 5xx. The Python client logs no HTTP
traffic, so this scan does not cover it; P8 and P9 are checked from the tap
instead. The claim about the classifier is from reading the SDK source (not
re-run: no -32020 was injected).

Raw stdio checks (not through the bridge) show why the bridge has to ask with
`initialize` first: a dual-era child serves whichever version its first claim
names for the whole life of the process.

- py2 first request `server/discover` gets a
  2026 result; a later `initialize` gets -32022 "connection is serving the
  2026-07-28 protocol; the initialize handshake is not accepted".
- py2 after `initialize`: a `server/discover` gets **-32600** "this connection
  serves the handshake protocol era; requests carrying the 2026-07-28 envelope
  are not accepted on it".
- ts2 after `initialize` (legacy pinned): `server/discover` gets **-32601**
  "Method not found".
- ts2x and py2x after a refused `initialize`: `server/discover` and an
  enveloped `tools/call` get 2026 results (2027-01-02).
- py2 and ts2 after an `initialize` with invalid params (`"roots": 5`), which
  they reject with -32602 and -32603, naming no version: a valid `initialize`
  succeeds. They are locked to 2025 all the same: `server/discover` gets
  -32600 from py2 and -32601 from ts2 (2027-01-02).
- ts1: `server/discover` fresh gets -32601; py1: -32602 "Invalid request
  parameters" (with a pydantic warning of tens of lines on stderr per request).

## Probe (`probe_http`, `probe_tools`)

Through a fresh bridge each, then the same after a 2025 client. Both start with
`server/discover`, so the bridge asks the child and a dual-era server answers
them as MCP v1. Observed:

| Server | `probe_http` | `probe_tools` |
|---|---|---|
| ts1 | Ok `e2e-ts-v1` 1.0.0, 2025-11-25 | Ok [echo, progress] |
| py1 | Ok `e2e-py-v1` 1.30.0, 2025-11-25 | Ok [echo, progress, poke, ask] |
| ts2, also after c1 (which works) | Ok `e2e-ts-v2` 2.0.0, 2025-11-25 | Ok, same four tools |
| ts2x | Ok `e2e-ts-v2` 2.0.0, 2026-07-28 | Ok, same four tools |
| py2, also after c1 (which works) | Ok `e2e-py-v2`, empty version, 2025-11-25 | Ok, same four tools |
| py2x | Ok `e2e-py-v2`, empty version, 2026-07-28 | Ok, same four tools |
| TS v2 `createMcpHandler`, `legacy: 'stateless'` and `'reject'`, direct | Ok `e2e-ts-v2-http` 2.0.0, 2026-07-28 | Ok [echo] |

On MCP v1 the bridge notes the probe as a refused client, `mcpwarp-desktop`.
The direct row has no bridge.
`processes/package_test.rs` binds its own endpoint and child (`Endpoint::bind`).

## Differences from the fakes

- The real 2.x SDKs serve one version for the life of the process, decided by
  their first request. `FakeEra::Dual` models Python 2.x: the first request of
  any kind locks it, except that an invalid `initialize` does not lock the
  fake, so that a bridge sending one is caught. TS v2 `serveStdio` differs: `server/discover` does not
  lock it, the first other request does (an enveloped request: 2026,
  `initialize`: 2025). On Automatic neither matters, since an `initialize` is
  always first.
- `FakeEra::DualStudio` models a server outside the two SDKs; nothing here
  runs one.
- `FakeEra::Modern` rejects an `initialize` with -32022 and `data` `supported`
  and `requested`. ts2x does the same; for Python the fixture does it (py2x).
- No server here rejects the bridge's `initialize` without naming its versions,
  hangs on it, or takes it as 2026-07-28; the bridge's second `initialize`, its
  `server/discover` and its refusal of such a handshake are covered by the unit
  tests only.
- The 400 that a child served as MCP v1 produces for a 2026 client's
  `server/discover` is written by the bridge; the child never sees the
  client's discover. On MCP v2 the client's discover is forwarded.
- The TS v2 client in `auto` mode falls back to `initialize` on the bridge's
  400 with -32600 and on a child's own 404 with -32601
  (O-ts1-v2). From its source it does so for any
  4xx except auth ones and -32022 with a mutual modern version, and does not
  try again when that `initialize` is refused (not re-run
  beyond those two cases).
- Python 2.x `MCPServer` has an empty `serverInfo.version` when the fixture
  gives none; the probe reports `Some("")`.
- `stdin-tap.mjs` is a Node tap that copies stdin to the server, so stdin EOF
  reaches it (all children exit with code 0 on stop), and writes every line
  to the log.
- The clients log response bodies for statuses of 400 and up, to be able to
  look for -32020.
- Python-client HTTP statuses are not logged (no `httpx` hooks added).

## Bridge or probe bugs

None found in the last run.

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
