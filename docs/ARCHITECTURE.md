# mcpwarp desktop — architecture brief

Product: a desktop app named **mcpwarp** that gives local MCP servers a public,
OAuth-protected URL through the mcpwarp tunnel, for users with no technical
background. It is a clean-slate project. It shares no code with
`../mcpwarp-tui-cli` and must not import, vendor or fork anything from it.

## Stack (decided, do not reopen)

- Tauri 2, Rust core in-process (no sidecar), Svelte 5 with runes, Vite, pnpm.
- Transport: `ws-mixer = { path = "../ws-mixer-rust" }`, lib `ws_mixer`.
  Use its defaults (rustls + platform verifier + `ring`). Pin every other
  rustls user in the graph to `ring`; never enable `aws-lc-rs`.
- Edition 2024. Rust 1.92 and Node 24 are installed locally.
- Bundle identifier `io.mcpwarp.desktop`, product name `mcpwarp`.
- Bundled Node 24 LTS and uv runtimes (phase 3, not now).
- Tokens live in the OS keychain via the `keyring` crate, never in plain files.

## Repository layout

```
mcpwarp-desktop/
  package.json, pnpm-lock.yaml, vite.config.ts, svelte.config.js
  src/                     Svelte 5 UI (runes only, no Svelte 4 stores/legacy syntax)
  src-tauri/               Tauri app: commands, events, tray, keychain, runtime wiring
  crates/
    mcpwarp-proto/         mcpwarp app envelope types + (de)serialisation, no I/O
    mcpwarp-core/          state machine, auth, relay, supervisor; no Tauri dependency
    stdio-bridge/          phase 3, stdio <-> streamable HTTP (and plain children that serve HTTP themselves)
  Cargo.toml               workspace: src-tauri + crates/*
  docs/
```

`mcpwarp-core` must compile and test with plain `cargo test` and must not
depend on `tauri`. The Tauri layer is glue only.

## Remote protocol (source of truth: `../mcpwarp-saas/docs/planning/high-level-design.md` §4–5, `cli-auth-contract.md`, `apps/tunnel/README.md`)

### Endpoints and defaults

| Setting | Default | Override |
|---|---|---|
| OIDC issuer | `https://auth.mcpwarp.io/realms/mcpwarp` | env `MCPWARP_AUTH_URL` + `MCPWARP_AUTH_REALM` |
| OAuth client id | `mcpwarp-cli` (public client, PKCE S256 required) | env `MCPWARP_AUTH_CLIENT_ID` |
| Tunnel | `wss://connect.mcpwarp.io` | env `MCPWARP_CONNECT_URL` |
| Dashboard | `https://web.mcpwarp.io` | env `MCPWARP_WEB_URL` |

Dev environment mirrors these under `*.dev.mcpwarp.io`. Settings must be
overridable from the app (hidden "advanced" section is fine) so dev can be
tested.

### Auth: OAuth device flow with PKCE

1. `GET {issuer}/.well-known/openid-configuration`; require
   `device_authorization_endpoint` and `token_endpoint`; use
   `end_session_endpoint` when present. Never hardcode endpoints.
2. `POST device_authorization_endpoint` form:
   `client_id, scope=openid offline_access, code_challenge, code_challenge_method=S256`.
3. Show `verification_uri_complete` (or `verification_uri` + `user_code`) and
   open the browser. Poll `token_endpoint` with
   `grant_type=urn:ietf:params:oauth:grant-type:device_code, device_code, client_id, code_verifier`
   every `interval` s (default 5); `slow_down` adds 5 s; `authorization_pending`
   continues; `expired_token`, `access_denied`, `invalid_grant` are terminal.
4. Refresh tokens rotate and are single-use. Only one refresh may be in flight
   per account; serialise it in-process. Treat a token as stale 60 s before
   `expires_at`. `invalid_grant` on refresh means logged out.
5. Store `{refresh_token, sub, email?, preferred_username?, issuer, client_id}`
   in the keychain under service `io.mcpwarp.desktop`, account = issuer hash.
   The access token and `expires_at` stay in memory only (Windows Credential
   Manager caps a blob at ~2.5 KB); a loaded entry is refreshed on first use.
6. Alternative: a personal access token `mcpwarp_pat_<12>_<43>` pasted by the
   user; sent verbatim as the bearer. No refresh.

### Tunnel connection

- `ws_mixer::Client::builder(connect_url).token(provider)...connect()`.
  Token provider returns `TokenError::Unavailable` for transient refresh
  failures and `TokenError::Fatal` for logged-out.
- `hello.meta = {"client":"mcpwarp-desktop","version":<app ver>,"os":<os>}`.
- Hold the `Events` receiver in one long-lived task for the connection's
  lifetime; dropping it closes the client.
- `Connected { reconnect: true }` for a new connection may arrive BEFORE the
  previous connection's `Disconnected`. Key all per-connection state on
  `conn_id`, never on event order.
- On EVERY `Connected`, send `register` for all locally enabled servers.
  `send_app` is never queued across reconnects.
- First token rejection is handled silently by the crate; a `Disconnected`
  with `fatal` and auth codes (401/403/4011) means "signed out, show login".
- 4014 with `close_reason` starting `CONNECTION_LIMIT:` = too many agents on
  the account; not fatal, reconnect with jitter and show a hint.
- Keepalive, backoff, drain are handled by the crate.

### App envelope (stream 0 `app` messages)

Every message is `{"mcpwarp":{"v":1,"op":"<op>", ...}}`.

| op | dir | payload |
|---|---|---|
| `register` | out | `services:[{name, kind:"stdio"\|"http"}]` (≤100) |
| `registered` | in | `services:[{name,id,url,created}]`, `errors:[{name,code,message,id?}]` |
| `unregister` | out | `services:[{name}]` |
| `unregistered` | in | `services:[{name,id}]` |
| `disable` | in | `{id, reason}` — dashboard disabled it; stop serving, keep config |
| `enable` | in | `{id, name}` — resume and re-register |
| `error` | in | `{code, message}`; `UNSUPPORTED_VERSION` is fatal; `OVERLOADED` → pause sends ~1 s |

Per-service error codes: `INVALID_NAME`, `USERNAME_REQUIRED` (user must pick a
username on the dashboard once), `SERVER_DISABLED`, `QUOTA_EXCEEDED` (link to
`{web}/settings`), `CONFLICT`, `INTERNAL`. Message-level: `BAD_REQUEST`,
`UNSUPPORTED_VERSION`, `UNKNOWN_OP`, `TOO_MANY_SERVICES`, `OVERLOADED`,
`CONNECTION_LIMIT`.

Name rule `^[a-z0-9]([a-z0-9-]*[a-z0-9])?$`, 1–30 chars, unique per account.
Public URL is `https://<name>-<username>.tunnel.mcpwarp.io/mcp` but the app
must display the `url` returned in `registered`, never build it.

### Request path (server-opened streams)

Each public MCP request becomes one server-opened `ws_mixer::Stream`:
raw HTTP/1.1 request bytes, then half-close; the agent writes a raw HTTP/1.1
response and half-closes. Streams carry no metadata: route by the `Host`
header against the hostnames of registered `url`s. Unknown host → 404,
disabled → 503, a server that runs here but isn't listening (a web
server child down, PHASE3.md §10) → 503 with `Retry-After`, no target →
502. Forward to the local target with hop-by-hop
headers stripped, `Host` rewritten to the target, no response-body deadline
(SSE must stream), compression off. Inbound path equal to the public URL path
(`/mcp`) maps to the target's path; otherwise pass the path through.
While waiting for response headers and while streaming the response, the
relay waits on the stream's close notification (`closed()`: reset or
connection loss, never a half-close) and on it drops the local request at
once.
Timeouts: 5 s connect, 30 s response headers. Use `hyper` 1.x for the local
HTTP client and a small hand-rolled HTTP/1.1 head parser (`httparse`) on the
stream side.

## Local model

```rust
enum Target { Http { url: Url }, Stdio { command, args, env_keys, cwd, transport }, Package { registry, package, version, command, args, env_keys, cwd, transport }, Unknown(serde_json::Value) } // Stdio/Package = phase 3 (env values in the keychain, version pinned); Unknown = written by a newer app, kept as is
enum Transport { Stdio /* default, not written */, Http { port: Option<u16>, path: Option<String> } } // JSON tag "mode"; PHASE3.md §10
struct ServerConfig { name: String, target: Target, enabled: bool }
enum ServerState { Pending, Active { id, url }, Rejected { code, message }, DisabledRemote { reason }, DisabledLocal, Failed }
```

Config persists as JSON in the Tauri app-config dir
(`~/Library/Application Support/io.mcpwarp.desktop/config.json` on macOS),
atomic write. Secrets never go there. Fields: `version` (written as 2;
missing = 1; a newer version is refused, not overwritten), `servers`,
`endpoints`, and three switches, all `false` when missing (older configs):
`traffic_stopped` (the kill switch, below), `keep_awake` and
`dev_custom_command` (shows the developer-only "Custom command" card).

### Stop all traffic (kill switch)

`traffic_set_stopped(true)` closes the tunnel at once (ws-mixer
`close_with`, no drain), aborts every relay task in flight, and the engine
then ignores `start` until it is turned off, so no redial path (auth change,
window-focus retry, `tunnel_reconnect`, app start, endpoint restart) can dial.
The tunnel state is `Stopped`. It does not sign out, does not touch or
disable servers and does not unregister them (the dashboard sees the agent
offline). `false` lifts the block and dials again if signed in; the next
`Connected` re-registers every enabled server like a fresh start. The flag
persists, so a stopped app stays stopped after relaunch. Stopping cuts first
and saves second (rolled back if the save fails); starting saves first. The
close reason is `CLIENT_STOPPED: traffic stopped by the user`. A kill
switch must always work: when the config couldn't be read at startup only
the save is refused; the switch still applies for this run, with a notice
that traffic starts again next launch.

"Pause all servers" (tray) unregisters servers one by one over a live tunnel;
"Stop all traffic" closes the tunnel itself. They are different on purpose
and both stay.

### Keep this computer awake

An idle-sleep assertion (`keepawake` crate, `idle` + `sleep`, never
`display`) owned by one dedicated thread, since on Windows the assertion
belongs to the thread that made it. It is held only while the `keep_awake`
setting is on AND the user is signed in (auth signed in and the tunnel has
not rejected the credentials) AND traffic is not stopped
(`should_hold` in `src-tauri/src/awake.rs`), re-evaluated on auth change,
the traffic switch, the setting, endpoint restarts and at startup, and
released on shutdown/Quit. If this system can't hold it, the setting is
turned back off, saved, and a `notice` says so. Closing a laptop lid still
sleeps the machine.

## Core <-> UI contract (Tauri)

Commands (UI → Rust): `auth_status`, `auth_begin_device_flow` (returns
`{verification_url, user_code, expires_in}` and starts polling),
`auth_cancel`, `auth_use_pat(token)`, `auth_logout`, `servers_list`,
`server_add(name, target)`, `server_remove(name)`, `server_set_enabled(name, bool)`,
`server_retry(name)` (register a rejected server again),
`server_restart(name)` (restart a server's process, clear "Keeps stopping"),
`server_set_env(name, env, renames?, transport?)` (the Settings sheet's
Save: env values to the keychain, names to the config, `null` deletes
one; `transport` sets direct or web server with optional port/path,
PHASE3.md §10; anything changed restarts the child once),
`features` (`{dev_custom_command, runtimes}`),
`runtimes_status` (bundled Node.js/uv: `{node, uv}` each `{present, version, path}`, plus `debug_build`),
`server_probe_http(url)` (POST initialize to see if it speaks MCP),
`server_discover_http(input)` (takes what the user typed; with no path, probes
`/mcp` then `/` and returns `{url, result, tried}` for the first that speaks
MCP, else for `/mcp`; a typed path is probed as is),
`package_lookup(registry?, input)`, `package_suggest(registry, text)` (npm
search for the Package field's autocomplete; `[]` for PyPI),
`package_test(test_id, spec)` (`spec.transport?`, `spec.port_hint?` for a
web server package, PHASE3.md §10),
`package_test_cancel(test_id)` (PHASE3.md §5),
`snapshot` (auth, tunnel, servers, pending notices, `keep_awake` and
`features` in one read), `tunnel_status`, `tunnel_reconnect` (close the tunnel and dial again;
a no-op while traffic is stopped), `traffic_set_stopped(stopped)` (the kill
switch; rolled back if saving fails, applied unsaved if the config couldn't
be read), `settings_get`, `settings_set(urls)`,
`keep_awake_set(enabled)` (returns `{enabled, held}`; no runtime restart),
`server_logs(name)`,
`server_logs_clear(name)`, `copy_to_clipboard(text)`, `open_url(url)`.

`settings_set` takes optional fields: one left out keeps its saved value,
`urls: null` resets to defaults. Fields pinned by `MCPWARP_*` env vars are
listed in `settings_get`'s `env_overrides` and are read-only in the UI; the
UI leaves them out, so env values are never copied into `config.json`.
`settings_get` also returns `keep_awake: {enabled, held}`.

Events (Rust → UI): `auth:changed`, `tunnel:state` (Idle/Dialing/Connected/
Backoff{retry_in}/Closed{fatal, hint}/SignedOut/Stopped), `servers:changed`
(`{tunnel, servers}`, the full list), `server:log` (`{seq, name, ts, line, source}`, source `app`|`stderr`|`stdout`)
— bounded ring buffer in Rust, `keep_awake:changed` (`{enabled, held}`),
`package:progress` (`{test_id, name, phase, line?}`, PHASE3.md §5),
`notice` (a message for a dismissible banner, e.g. the config couldn't be
read or a tray action failed).

Snapshots over deltas: the UI should be able to rebuild from `snapshot`
at any time.

## Running it

- `pnpm install` once.
- `pnpm tauri dev` runs the app with the UI hot-reloading.
- Tests: `cargo test --workspace` (core and Tauri glue) and `pnpm test`
  (vitest, plain TS helpers). `pnpm check` type-checks the UI;
  `cargo clippy --workspace --all-targets -- -D warnings` must stay clean.

## UX principles for this phase

- First launch: one "Sign in" button. Device flow: show the code big, open
  browser, auto-advance when polling succeeds.
- Empty state: "Add a server" with cards. This phase ships only
  "Running on my computer" (URL or port; probe shows green/red before saving).
- Server row: name, status dot, public URL, Copy button, and inline buttons
  (Connect / Pause or Resume / Logs / Settings for servers that run here /
  Remove). Remove asks first with an
  inline confirmation in the same spot. Plain words, no protocol jargon.
- Tray icon with connection state (a hollow red ring while traffic is
  stopped), Open, Pause all servers, Stop all traffic / Start traffic and
  Quit. Closing the window hides to tray; the tunnel keeps running.
- While traffic is stopped the status bar reads "Stopped by you" with
  "Start traffic", server rows read "Stopped", and "Staying awake" shows
  only while the keep-awake assertion is actually held.
- macOS first; code must compile for Windows and Linux but needs no polish.

## Phase 3: "From a package" servers

Design lives in [PHASE3.md](PHASE3.md): the `stdio-bridge` crate (one child
process exposed as Streamable HTTP on loopback, so the relay is unchanged),
the `ProcessManager` supervisor in `mcpwarp-core`, bundled Node/uv
runtimes, the package install and test flow, config v2 and the contract
additions. It supersedes the `Target::Stdio` line under "Local model"
(env values move to the keychain; a `Package` target is added).
PHASE3.md §10 adds packages that serve HTTP themselves: no bridge, the
child gets `PORT`, mcpwarp waits for it to listen, finds the MCP path and
points the relay route at `http://127.0.0.1:<port><path>`; the route
follows the child through `ProcessManager::subscribe_targets` and is
marked down (503 + `Retry-After`, no connection to the port) whenever the
child isn't up. A fixed port another program holds is refused before
anything starts. Such a child listens without auth like it would when run
by hand; the public path still goes only through the relay's exact
`Host` match.

## Rules for every agent on this repo

- Never commit. The user commits.
- Never read or import from `../mcpwarp-tui-cli`.
- Protocol questions: read `../mcpwarp-saas/docs/planning/` and
  `../ws-mixer-spec/docs/`, and `../ws-mixer-rust/src` for the crate API.
- No background processes left running; bound anything you spawn.
