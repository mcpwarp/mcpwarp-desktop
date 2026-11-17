# Real-SDK end-to-end results

What the stdio bridge (`crates/stdio-bridge`) and the endpoint probe
(`crates/mcpwarp-core/src/probe.rs`) do in front of real MCP SDK servers and
clients, as opposed to the fake children in `stdio-bridge/src/pipe/tests.rs`.
Observed on 2026-11-17, macOS 27.2.1 arm64, bundled Node.js 24.21.0 and uv
0.12.19 (uv's managed CPython 3.13.15), at commit `61077c6` plus the test.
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
Installs took under 10 s and the cases about 50 s (the soak, P13, sets the
length), about a minute in all, in runs on one macOS machine. CI runs it
nightly and on a manual run with `sdk_e2e: true`, next to the packages test,
on all three OSes, with a 15 minute step timeout. Its `if:` also needs the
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
copies stdin to the server and appends every line, with a timestamp taken
before the chunk is written to the server, to `LOG`; stdout and stderr pass
straight through. The tap exits 0 when the child exits 0 and non-zero when the
child dies by a signal. Before its first step a case waits (up to 60 s, a clear
failure on timeout) for the `e2e-... ready` line that every fixture server
prints on stderr: the core probe gives `server/discover` only 3 s, so a slow
cold start would make it fall back to `initialize` and lock a dual-era TS v2
server to 2025. The Python server prints it after its imports and tool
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

Each row is a fresh bridge and child, clients run in the listed order.
"Probes" is the number of `server/discover` lines from the bridge the child
received, from the tap. Statuses are what the client saw. Identical in the
runs except timings.

Asserted by the test in every case: the child exits with code 0 on stop, the
tap log exists and is not empty, and the TS clients' logs hold no -32020 or
5xx. The table below names, per case, what is asserted (stable properties of
our bridge and probe); anything else in a row is observed and not asserted.

| # | Server | Clients | Observed |
|---|---|---|---|
| P1 | ts1 | c2a, c1 | c2a: `discover` 400 (json, -32600 "needs the initialize handshake of an earlier protocol version", written by the bridge, not forwarded) then `initialize` 200 and a 2025-11-25 session, progress 3/3: fell back. c1 works. Asserted: c2a worked and fell back; its first HTTP exchange is `server/discover` answered 400; it negotiated a 2025 version; c1 worked; exactly 1 bridge probe; 0 client discovers. Observed, not asserted: the -32600 text and that it is written by the bridge, the 2025-11-25 session, progress 3/3 as such, the note "speaks a pre-2026 MCP version". |
| P2 | py1 | c2a, c2a, c1 | Same statuses as P1, both c2a fell back, c1 works. Asserted: all three clients worked, both c2a fell back, exactly 2 bridge probes, 0 client discovers. The second probe is a fresh one: the first `initialize` resets the soft verdict from probe 1, and the second c2a is the next client to ask (observed within about 3 s of the first). Observed, not asserted: note "answered server/discover with an error; taking it for a pre-2026 one for now" twice, about 195 child stderr lines in those seconds. |
| P3 | ts2x | c2a + listen, c1 | c2a: `discover` 200, `tools/list`, `tools/call` (progress 3/3), `subscriptions/listen` 200, honored `{toolsListChanged: true}`, `list_changed` arrived after `poke`, closed `local` with `notifications/cancelled` 202; no session header on any request; `Mcp-Method`, `Mcp-Name` and `MCP-Protocol-Version: 2026-07-28` on the `tools/call` requests; no `initialize`. c1: `initialize` 400, body the child's -32022 `{"supported":["2026-07-28"],"requested":"2025-11-25"}`, v1 error text "Streamable HTTP error: Error POSTing to endpoint: {...}" with that body in it, no session. Asserted: c2a (`modern_stateless`) worked, negotiated 2026-07-28, sent no `initialize`, got 200 on at least one `server/discover` and on all of them, and no request carried a session; the `tools/call` requests carried `Mcp-Method: tools/call`, an `Mcp-Name` and `MCP-Protocol-Version: 2026-07-28`; listen honored `toolsListChanged`, `list_changed` arrived, and the `subscriptions/listen` POST got 200; c1 failed with an error naming 2026-07-28 and sent at least one `initialize` POST and all of them got 400 (`readable`), each with -32022 in the body; the child's stdin shows exactly one `notifications/cancelled` from the bridge (carrying its clientInfo, so enveloped) and none without metadata. Observed, not asserted: `tools/list`, the `notifications/cancelled` 202, the exact error texts, 1 probe plus the client's own discover forwarded. |
| P8 | ts1 | cpy | Works, progress 3/3. The Python client has no HTTP log, so the tap stands in. Asserted: cpy worked, the child saw `initialize` (it fell back), exactly 1 bridge probe, 0 client discovers. |
| P9 | ts2x | cpy | Works on 2026, progress 3/3. Asserted: cpy worked and the child saw no `initialize`. Observed, not asserted: it saw the client's own discover. |
| P10 | ts2x | c2p | Works on 2026-07-28, no fallback. Asserted: `modern_stateless`, as for c2a in P3 (worked, negotiated 2026-07-28, no `initialize`, `server/discover` 200 at least once and always, no session). |
| P11 | ts1 | c2p | Fails at connect, exit 1: `Version negotiation failed: the server did not offer pinned protocol version 2026-07-28 via server/discover (no fallback in pin mode)`. `discover` 400 from the bridge; no `initialize` sent. Asserted: a non-zero exit with an error naming 2026-07-28, no `initialize`, 0 client discovers. |
| P12 | ts2x | c2l | `initialize` 400, -32022 naming `2026-07-28`; error text "Error POSTing to endpoint: {...}" includes it. Asserted: `readable` (non-zero exit, error text names 2026-07-28, at least one `initialize` POST and all of them 400) and that `initialize` was sent. The -32022 code is observed, not asserted. |
| P13 | py1 | c2a, then 2 s of rest, 20 times (about 50 s), bridge `probe_timeout` 3 s (T) | Every client works (fell back each time). Soak of the soft verdict: probe 1 at 0 gets a soft answer (-32602); the first `initialize` resets it, so probe 2 (the next client) is fresh; from there the wait before a client request may probe again is T x 1, 2, 4 from the last soft answer. Two runs with the ready wait: probes at 0, 2.4, 7.3, 14.6, 26.8 s in both; gaps from probe 2 on 4.9 / 7.3 / 12.2 s. Before the ready wait probe 2 came at 4.0 and 4.4 s (not investigated). About 510 child stderr lines in all. Asserted: every client works, 0 client discovers, 5 to 7 bridge probes (a bridge probing on each of the 20 requests would show 20), gap probe 2 to 3 at least T, probe 3 to 4 at least 2T, and probe 4 to 5 at least 4T. The fifth probe is always due before the last request: the soak has fixed 2 s rests, so a client period P is at least 2 s, the last request is at about 19 P and the fifth probe is due by about 4 P + 21 s. |

Never in any run: a -32020 or "Missing ... clientCapabilities" response, a 5xx,
or a child that needed a signal to stop. The TS v2 client turns a -32020 on
its probe into a silent fallback, so the test scans every logged body and
error text of the TS clients for it (they log bodies of responses with status
400 and up) and their statuses for a 5xx. The Python client logs no HTTP
traffic, so this scan does not cover it; P8 and P9 are checked from the tap
instead. The claim about the classifier is from reading the SDK source (not
re-run: no -32020 was injected).

Not asserted beyond the checks every case gets (above) and P5's probe count;
these rows record what the SDKs do depending on which era reaches a fresh
child first:

| # | Server | Clients | Observed |
|---|---|---|---|
| P4 | ts2 | c2a, c1 | c2a works on 2026. c1: `initialize` 400, -32022 "Unsupported protocol version: 2025-11-25", `supported: ["2026-07-28"]`, `requested: "2025-11-25"`. Child log: `factory era=modern`, then `Rejected 2025-era request on a modern-only stdio connection`. 1 probe plus c2a's own discover. |
| P5 | ts2 | c1, c2a, c2a | c1 works (child pinned to 2025: `factory era=legacy`). Each c2a: `discover` 400 (-32600 "needs the initialize handshake; ... (it negotiated 2025-11-25)", from the bridge), fell back, works on 2025-11-25. Nobody gets 2026. 1 probe, sent after c1's `initialize` (under 1 s after it), answered explicitly as "no such method": note "speaks a pre-2026 MCP version", never asked again. The only asserted part of this row: exactly 1 bridge probe (regression test for "only 'no such method' settles a child as legacy for good"). |
| P6 | py2 | c2a + listen, c1 | c2a works on 2026 including listen. c1: `initialize` 400, -32022 "connection is serving the 2026-07-28 protocol; the initialize handshake is not accepted", `supported: ["2026-07-28"]`, `requested: "2025-11-25"`. Asserted: only that the child's stdin shows exactly one `notifications/cancelled` from the bridge (carrying its clientInfo, so enveloped) and none without metadata; the rest is observed. |
| P7 | py2 | c1, c2a, c2a | c1 works (pinned to 2025). Each c2a: `discover` 400, fell back, works on 2025-11-25. The one bridge probe (sent after c1's `initialize`, within about 3 s of it) got an error that the bridge takes as soft: note "answered server/discover with an error; taking it for a pre-2026 one for now" (it would be asked again with backoff). |

Order decides. The ts2 and py2 children serve whichever era arrives first for
the whole life of the process; the other era gets the 400 above. Raw stdio
checks, in the same session (not through the bridge), show why:

- py2 first request `server/discover` (what the bridge's probe sends) gets a
  2026 result; a later `initialize` gets -32022 "connection is serving the
  2026-07-28 protocol; the initialize handshake is not accepted".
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
| ts2 after c1 | Ok, 2025-11-25 | Ok |
| py2 after c1 | Ok, version `""`, 2025-11-25 | Ok |
| TS v2 `createMcpHandler`, `legacy: 'stateless'` and `'reject'`, direct | Ok `e2e-ts-v2-http`, 2026-07-28 | Ok [echo] |

Asserted: all of these are Ok with the right name, the right tools, a 2025
protocol for the 2025-only servers and 2026-07-28 for the fresh 2026-capable
ones and the direct servers. The protocol of "ts2/py2 after c1" is printed,
not asserted. Probe calls took from a few ms to under 100 ms in the latest
runs, with the harness waiting for the child's ready line first; the first
call to a fresh child is the slowest. Runs on one macOS machine; figures
elsewhere will differ.

Probing a fresh py2 through the bridge pins that child to 2026 (its first
request is the bridge's own probe). `processes/package_test.rs` binds its own
endpoint and child (`Endpoint::bind`, line 334), so the package test is not
affected; the pinning would matter if a probe were ever pointed at a running
server's bridge.

## Differences from the fakes

- The fake `FakeEra::DualConcurrent` child serves 2025 and 2026 at once for
  its whole life. No real SDK stdio server does (P4 to P7), so only tests of
  routing and ids use it. The `matrix_ts_style_dual_child_*` and
  `matrix_py_style_dual_child_*` tests in `pipe/tests.rs` run the bridge
  against `FakeEra::DualTs` and `DualPy`, which lock one era for life as the
  SDKs do. Observed per SDK:
  - TS v2 `serveStdio`: `server/discover` does not pin; the first other request
    does (an enveloped request: 2026, `initialize`: 2025).
  - Python 2.x: the first request of any kind pins, including the bridge's
    own probe, so a fresh Python 2.x child behind the bridge is a 2026 child
    unless a 2025 client's `initialize` comes first. The bridge starts a probe
    only on a 2026 request or a rejected `initialize`, so in P7 the order is
    fixed: c1 finishes before the first c2a starts, and the probe follows
    c1's `initialize`.
- A 2025 client on a child pinned to 2026 gets the child's own -32022 as a
  400, readable and naming `2026-07-28`, as the fakes expect of a 2026-only
  child; only a `FakeEra::DualConcurrent` fake would have served it.
- Python 2.x pinned to 2025 answers the bridge's re-probe with -32600, which
  the bridge treats as soft (re-probed with backoff, never settled). TS v2
  pinned to 2025 answers -32601 (settled as legacy, asked once). TS v1
  answers -32601 and py1 -32602 (soft). All four seen in raw stdio and in the
  bridge notes. For py1 the second probe comes right after the first
  `initialize` (the soft verdict is reset), seen at 0 and 1.3 to 2.4 s.
- The 400 that a legacy child produces for a 2026 client's `server/discover`
  is written by the bridge (the child never sees the client's discover; the
  tap shows 0 client discovers in P1, P2, P5, P7, P8, P11, P13, asserted in
  all but P5 and P7). For 2026 children the client's discover is forwarded
  (1 in P3, P4, P6, P9, P10, not asserted).
- The TS v2 client in `auto` mode falls back to `initialize` on the bridge's
  400 with -32600 (P1, P2, P5, P7, P13). From its source it does so for any
  4xx except auth ones and -32022 with a mutual modern version (not re-run
  beyond the -32600 case).
- The probe's `initialize` leg reports 2025-06-18 for a fresh legacy child but
  2025-11-25 once a client has initialized it (ts2 and py2 after c1): the
  version is the connection's.
- Python 2.x `MCPServer` has an empty `serverInfo.version` when the fixture
  gives none; the probe reports `Some("")`.
- `stdin-tap.mjs` is a Node tap that copies stdin to the server, so stdin EOF
  reaches it (all children exit with code 0 on stop), and writes a timestamp
  per line.
- The clients log response bodies for statuses of 400 and up, to be able to
  look for -32020.
- Python-client HTTP statuses are not logged (no `httpx` hooks added).

## Bridge or probe bugs

None found. Nothing was fixed and no production code changed. The soft-verdict
backoff (default `probe_timeout` 15 s, doubling) is exercised by P13 with a 3 s
`probe_timeout`, through 1x, 2x and 4x waits; the 8x wait and the cap were not
reached.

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
  injected -32020, a soak at the default 15 s `probe_timeout`.
