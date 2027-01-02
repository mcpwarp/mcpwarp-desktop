# mcpwarp desktop — architecture

Product: a desktop app named **mcpwarp** that gives local MCP servers a public,
OAuth-protected URL through the mcpwarp tunnel, for users with no technical
background. It is a clean-slate project.

## Stack

- Tauri 2, Rust core in-process (no sidecar), Svelte 5 with runes, Vite, pnpm.
- Transport: `ws-mixer = "0.2.1"`, lib `ws_mixer`, and the mcpwarp layer
  on top of it, `ws-mixer-mcpwarp = "0.1.1"`, lib `ws_mixer_mcpwarp`: both
  from crates.io ([PHASE4-TRANSPORT.md](PHASE4-TRANSPORT.md)). An
  unreleased upstream change is tested through a local `[patch.crates-io]`
  override, never committed ([RELEASING.md](RELEASING.md)). Use their
  defaults (rustls + platform verifier + `ring`). Pin every other rustls
  user in the graph to `ring`; never enable `aws-lc-rs`.
- Edition 2024, Rust 1.92 or newer (`rust-version` in `Cargo.toml`).
  CI and the release builds use Node 24 for the UI.
- Bundle identifier `io.mcpwarp.desktop`, product name `mcpwarp`.
- Bundled Node 24 LTS and uv runtimes.
- Tokens live in the OS keychain via the `keyring` crate, never in plain files.

## Repository layout

```
mcpwarp-desktop/
  package.json, pnpm-lock.yaml, vite.config.ts, svelte.config.js
  src/                     Svelte 5 UI (runes only, no Svelte 4 stores/legacy syntax)
  src-tauri/               Tauri app: commands, events, tray, keychain, runtime wiring
  crates/
    mcpwarp-core/          state machine, auth, relay, supervisor; no Tauri dependency
    stdio-bridge/          phase 3, stdio <-> streamable HTTP (and plain children that serve HTTP themselves)
  Cargo.toml               workspace: src-tauri + crates/*
  docs/
```

`mcpwarp-core` must compile and test with plain `cargo test` and must not
depend on `tauri`. The Tauri layer is glue only.

## Remote protocol

The protocol and auth contracts are defined by the mcpwarp service; this
section describes the parts the app relies on.

### Endpoints and defaults

| Setting | Default | Override |
|---|---|---|
| OIDC issuer | `https://auth.mcpwarp.io/realms/mcpwarp` | env `MCPWARP_AUTH_URL` + `MCPWARP_AUTH_REALM` |
| OAuth client id | `mcpwarp-cli` (public client, PKCE S256 required) | env `MCPWARP_AUTH_CLIENT_ID` |
| Tunnel | `wss://connect.mcpwarp.io` | env `MCPWARP_CONNECT_URL` |
| Dashboard | `https://web.mcpwarp.io` | env `MCPWARP_WEB_URL` |
| Updates | `https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/latest.json` | env `MCPWARP_UPDATE_URL` (https only in release builds; not in the advanced settings) |

Settings must be overridable from the app (hidden "advanced" section is
fine) so other environments can be tested.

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

- `Identity::apply(ws_mixer::Client::builder(connect_url).token(provider))...connect()`.
  Token provider returns `TokenError::Unavailable` for transient refresh
  failures and `TokenError::Fatal` for logged-out.
- Identity is the SDK's: `hello.meta = {"client":"sdk-rust","version":<ws-mixer-mcpwarp ver>,"os":<os>,"integration":<uuid>}`,
  `X-Mcpwarp-Integration` and `User-Agent` on the upgrade. The product is
  identified by `integration`, one constant UUID for mcpwarp desktop
  (`engine::INTEGRATION`, never per install), and
  `hello.agent.runtime = "mcpwarp-desktop/<app ver>"`.
- Hold the `Events` receiver in one long-lived task for the connection's
  lifetime; dropping it closes the client.
- `Connected { reconnect: true }` for a new connection may arrive BEFORE the
  previous connection's `Disconnected`. Key all per-connection state on
  `conn_id`, never on event order.
- One `ws_mixer_mcpwarp::session::Session` per enabled server, all on the
  one client. On EVERY `Connected`, every session's `on_welcome` (that is
  the `register`) is queued through the connection's frame slot and runs in
  config order, one at a time; every `drain` and `disconnected` goes to
  every session;
  the engine runs the commands they queue and never encodes a `register`
  itself. A session assumes it owns its connection (MCPWARP.md §3.2 One
  controller per connection), so the engine keeps one
  `register`/`unregister` in flight per connection (`engine/frames.rs`):
  the inputs that make a session send (welcome, register retry, `enable`,
  `close`) wait in a FIFO until the previous frame is answered, and a
  `registered`, `unregistered` or whole-frame `error` goes only to the
  session whose frame is on the wire; `disable`, `enable` and `conflict`
  go to every session. A reply for a session that ended meanwhile is
  swallowed and frees the slot; `OVERLOADED` keeps it for that session's
  re-send. The line belongs to one connection: a replacement's welcome or
  the connection's end drops it. PHASE4-TRANSPORT.md §1.1 has the rules.
  `send_app` is never queued across reconnects.
- First token rejection is handled silently by the crate; a `Disconnected`
  with `fatal` and auth codes (401/403/4011) means "signed out, show login",
  and stops the servers mcpwarp runs until a sign-in (PHASE3.md "When a
  child runs").
- 4014 with `close_reason` starting `CONNECTION_LIMIT:` = too many agents on
  the account; not fatal, reconnect with jitter and show a hint.
- A `drain` with reason `replaced` is a take-over of the whole connection:
  no redial (vetoed by `Identity::apply`), close at once
  (`close_immediate`), tunnel `Closed` (not fatal) with a hint.
- Keepalive, backoff, drain are handled by the crate. `Redial` events are
  logged; they add nothing the `Backoff` state lacks.

### App envelope (stream 0 `app` messages)

Every message is `{"mcpwarp":{"v":1,"op":"<op>", ...}}`.

| op | dir | payload |
|---|---|---|
| `register` | out | `services:[{name, kind:"stdio"\|"http"}]`, exactly one service |
| `registered` | in | `services:[{name,id,url,created}]`, `errors:[{name,code,message,id?}]` |
| `unregister` | out | `services:[{name}]`, exactly one service |
| `unregistered` | in | `services:[{name,id}]` |
| `disable` | in | `{id, reason}` — dashboard disabled it; stop serving, keep config |
| `enable` | in | `{id, name}` — resume and re-register |
| `conflict` | in | `{id, name, reason}` — another connection took this name; that server stops and is never re-registered by itself |
| `error` | in | `{code, message}`; `UNSUPPORTED_VERSION` is fatal; `OVERLOADED` → the session whose frame was in flight re-sends it after `1 s … 30 s`, nothing else goes out meanwhile |

The crate encodes and decodes all of this (`ws_mixer_mcpwarp::session`,
`decode_envelope`, `encode_unregister`); the engine never builds a
`register`. Per-service error codes (`RegisterErrorCode`, MCPWARP.md §2.5):
transient ones (`INTERNAL`, `NO_RESPONDERS`, `TIMEOUT`, `ABORTED`,
`CONNECTION_LOST`, `MALFORMED_REPLY`, `UNAVAILABLE`, `SERVICE_ERROR`) are
retried by the session on the same connection after `1 s, 2 s, 4 s … 30 s`
and never shown as rejected; `SERVER_DISABLED` is the dashboard pause;
everything else, unknown codes included, is a refusal (`Rejected`):
`INVALID_NAME`, `USERNAME_REQUIRED` (user must pick a username on the
dashboard once), `QUOTA_EXCEEDED` (link to `{web}/settings`), `CONFLICT`,
the RPC pass-throughs. A per-service `conflict` shows as `Rejected` with
code `TAKEN_OVER`; only that server's own `server_retry` (also while
offline: the next welcome registers it), resume or re-add takes the name
back. The retry of rejected servers on window focus skips it (§3.3, no
ping-pong). Message-level: `BAD_REQUEST`, `UNSUPPORTED_VERSION`,
`UNKNOWN_OP`, `TOO_MANY_SERVICES`, `OVERLOADED`, `CONNECTION_LIMIT`.

Name rule `^[a-z0-9]([a-z0-9-]*[a-z0-9])?$`, 1–30 chars, unique per account.
Public URL is `https://<name>-<username>.tunnel.mcpwarp.io/mcp` but the app
must display the `url` returned in `registered`, never build it.

### Request path (server-opened streams)

Each public MCP request becomes one server-opened `ws_mixer::Stream`:
raw HTTP/1.1 request bytes, then half-close; the agent writes a raw HTTP/1.1
response and half-closes. Each stream goes to
`ws_mixer_mcpwarp::bridge::serve_stream` with one `Host`-dispatching
handler (`relay::Dispatch`); the SDK owns the HTTP side: 64 KiB / 10 s
head limits, only `/mcp` is served (any other path `404
{"error":"not_found"}`, never passed through), the body is buffered up to
4 MiB (`413` above), responses stream chunk by chunk (SSE), and a reset
or lost connection (never a half-close) drops the handler and its local
request at once. Streams carry no metadata: route by the `Host` header
against the hostnames of registered `url`s; `Host` is the security
boundary. Per `Host`, after the head and before any body byte
(`ServeContext::state_for_request`): a name another connection took over
(`conflict`) → RESET `CANCEL` on any path, paused here or disabled on the
dashboard → `503 {"error":"service disabled"}` on `/mcp` (so it beats the
`413`). Then the handler, after the body: unknown host → `404
{"error":"not_found"}`, a server that runs here but isn't listening (a web
server child down, PHASE3.md §10) → 503 with `Retry-After` and a fixed
public reason, no target → 502.
Otherwise the request goes to the server's cached
`ws_mixer_mcpwarp::bridge::Target` (one per server and local URL, rebuilt
when the URL changes): `/mcp` maps onto the target's whole path, the
inbound query is appended after the target's own, `Host` becomes the
target's, `x-forwarded-host`/`x-forwarded-proto` carry the public ones,
compression off, no response-body deadline. 30 s for response headers
(`504`), unreachable `502`; both are the SDK's byte-exact replies
(`bridge::target_reply` tells them from the local server's own). Full
precedence in PHASE4-TRANSPORT.md §2.

## Local model

```rust
enum Target { Http { url: Url }, Stdio { command, args, env_keys, cwd, transport, mcp_version }, Package { registry, package, version, command, args, env_keys, cwd, transport, mcp_version }, Unknown(serde_json::Value) } // Stdio/Package = phase 3 (env values in the keychain, version pinned); Unknown = written by a newer app, kept as is
enum Transport { Stdio /* default, not written */, Http { port: Option<u16>, path: Option<String> } } // JSON tag "mode"; PHASE3.md §10
enum McpVersionSetting { Auto /* default, not written */, V1, V2 } // JSON key "mcp_version": "auto" | "v1" | "v2"; PHASE3.md §0
struct ServerConfig { name: String, target: Target, enabled: bool }
enum ServerState { Pending, Active { id, url }, Rejected { code, message }, DisabledRemote { reason }, DisabledLocal, Failed }
```

Config persists as JSON in the Tauri app-config dir
(`~/Library/Application Support/io.mcpwarp.desktop/config.json` on macOS),
atomic write. Secrets never go there. Fields: `version` (written as 2;
missing = 1; a newer version is refused, not overwritten), `servers`,
`endpoints`, and two switches, both `false` when missing (older configs):
`traffic_stopped` (the kill switch, below) and `keep_awake`.
`skip_update_check` is `false` when missing too, so the update check is on.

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

### Updates

`src-tauri/src/update.rs`, with `tauri-plugin-updater` called from Rust
only (the UI has no capability for it).

**The check.** While "Check for updates" is on (the default), one task reads
the `latest.json` of the release GitHub marks as Latest, 30 s after launch.
After an answer the next check is 24 h later; after a failure (offline,
timeout, any error status, an unreadable answer) it is 1 h later, since a
launch at login may come before the network. The timers count time the app
is running and awake, so a laptop that sleeps checks less often than once a
calendar day. A newer version shows "Update available: <version>" in the
app bar; a later answer with nothing newer clears it. Failures are silent,
logged at debug level only. Turning the setting off aborts the task and
clears the notice; turning it on starts a new one.

**What the notice leads to** (`how`) depends on how this copy was
installed: the bundle type Tauri's bundler wrote into the program, and on
macOS its path.

| Copy | `how` | Click |
|---|---|---|
| macOS `.app`, Windows setup.exe, AppImage | `install` | Dialog, then it replaces itself |
| macOS `.app` on a read-only disk (the DMG, or translocated) | `move_first` | Dialog: move it to Applications first |
| Windows `.msi` | `setup_exe` | Release page; the setup.exe takes over from the .msi |
| `.deb`, macOS dev builds, an AppImage unpacked by hand | `download` | Release page |

A Windows or Linux program without a bundle type (a dev build, or one built
without Tauri's bundler) never shows a notice: `latest.json` has no entry for
it, so its checks count as failed. Every package of a release has one; the
build jobs check that.

An AppImage replaces the file `APPIMAGE` names, and only if the AppImage's own
runtime started the program: it runs from the folder in `APPDIR`, named
`.mount_…` or `appimage_extracted_…`. A copy unpacked by hand can inherit
`APPIMAGE` from another AppImage's terminal and would overwrite that file.

The release page is
`https://github.com/mcpwarp/mcpwarp-desktop/releases/tag/v<version>`, built
from the version, never taken from the answer.

**The install** starts only from the dialog. It checks again (an even newer
release is installed instead; none any more is a failure), downloads into
memory, and checks the signature against the public key in
`tauri.conf.json` and the signed version against the announced one
(`requireSignedVersion`). Until then nothing is written. Then:

- macOS, AppImage: replace the files, stop the servers and the tunnel,
  restart. A failure leaves the servers running.
- Windows: write the installer, stop the servers and the tunnel (their
  files are locked while they run), start the installer, exit. If Windows
  doesn't start it, the app restarts itself.

One install runs at a time. Cancel works until the download is done. An
install goes on when the window is closed or the setting is turned off, and
a daily check that ends meanwhile is dropped. Quit during a download writes
nothing; while files are being replaced Quit waits for that (`replacing` in
`state.rs`), then exits without restarting. Before handing over, the app
writes the new version to `updating-to` in its data folder; the next start
reads and deletes it, shows the window even with `--autostart`, and shows a
banner if it isn't that version.

There is no way back to an older version, and the app doesn't notice by
itself that a new version fails to start.

Privacy: unauthenticated `GET`s to `github.com` (which redirects to
`release-assets.githubusercontent.com`) with the app's `User-Agent`
(`mcpwarp-desktop/<version>`); GitHub sees that and the computer's IP
address about once a day (hourly while checks fail), and at an install. No
token, account or server information is sent.

### Shutdown

Quit and an update both end in `AppState::shutdown`, which has 5 s in all:
for the config lock, the keep-awake assertion, the tunnel and the servers'
processes. When the time is up, processes still running are killed by their
pidfiles and the app goes on to exit.

## Core <-> UI contract (Tauri)

Commands (UI → Rust): `auth_status`, `auth_begin_device_flow` (returns
`{verification_url, user_code, expires_in}` and starts polling),
`auth_cancel`, `auth_use_pat(token)`, `auth_logout` (closes the tunnel,
forgets the credentials, then stops the servers' processes until the next
sign-in; nothing is paused), `servers_list`,
`server_add(name, target)`, `server_remove(name)`, `server_set_enabled(name, bool)`,
`server_retry(name)` (register a rejected server again),
`server_restart(name)` (restart a server's process, clear "Keeps stopping"),
`server_set_env(name, env, renames?, transport?, mcp_version?)` (the
Settings sheet's Save: env values to the keychain, names to the config,
`null` deletes one; `transport` sets direct or web server with optional
port/path, PHASE3.md §10; `mcp_version` who decides a direct server's MCP
version, PHASE3.md §0; anything changed restarts the child once),
`program_check(command, args, cwd)` (what a program would run as, to confirm
before adding it) and `program_pick` (the system's file picker; both
PHASE3.md §5),
`features` (`{runtimes}`),
`runtimes_status` (bundled Node.js/uv: `{node, uv}` each `{present, version, path}`, plus `debug_build`),
`server_probe_http(url)` (POST `server/discover`, then `initialize` for a
server that is not recognisably 2026-07-28, to see if it speaks MCP),
`server_discover_http(input)` (takes what the user typed; with no path, probes
`/mcp` then `/` and returns `{url, result, tried}` for the first that speaks
MCP, else for `/mcp`; a typed path is probed as is),
`package_lookup(registry?, input)`, `package_suggest(registry, text)` (npm
search for the Package field's autocomplete; `[]` for PyPI),
`package_test(test_id, spec)` (`spec.transport?`, `spec.port_hint?` for a
web server package, PHASE3.md §10),
`package_test_cancel(test_id)` (PHASE3.md §5),
`snapshot` (auth, tunnel, servers, pending notices, `keep_awake`,
`features` and `update` in one read), `tunnel_status`, `tunnel_reconnect` (close the tunnel and dial again;
a no-op while traffic is stopped), `traffic_set_stopped(stopped)` (the kill
switch; rolled back if saving fails, applied unsaved if the config couldn't
be read), `settings_get`, `settings_set(urls)`,
`keep_awake_set(enabled)` (returns `{enabled, held}`; no runtime restart),
`update_check_set(enabled)`, `update_install` (returns at once;
`update:changed` follows it) and `update_cancel` (also clears a failure), all
three returning `{enabled, available, install}`: `available`
`{version, url, how}` or `null`, `install` `null` or `{step}` with `step`
`downloading` (`version`, `received`, `total`), `installing` or `failed`
(`why`, `path?`),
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
`update:changed` (`{enabled, available, install}`; during a download once
per megabyte),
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
  "Already running" (URL or port; probe shows green/red before saving).
- Server row: name, status dot, public URL, Copy button, a "?" that opens
  client setup help, and inline buttons (Pause or Resume / Logs / Settings
  for servers that run here / Remove). Remove asks first with an
  inline confirmation in the same spot. Plain words; the only protocol
  names on screen are MCP v1 and MCP v2 (a stdio server's version).
- Tray icon with connection state (a hollow red ring while traffic is
  stopped), Open, Pause all servers, Stop all traffic / Resume traffic and
  Quit. Closing the window hides to tray; the tunnel keeps running.
- While traffic is stopped the app bar reads "All traffic stopped" with
  "Resume traffic", server rows read "Stopped", and "Staying awake" shows
  only while the keep-awake assertion is actually held. App bar layout and
  states: `docs/UX.md`.
- macOS first; code must compile for Windows and Linux but needs no polish.

## Phase 3: "From a package" servers

Design lives in [PHASE3.md](PHASE3.md): the `stdio-bridge` crate (one child
process exposed as Streamable HTTP on loopback, so the relay is unchanged),
the `ProcessManager` supervisor in `mcpwarp-core`, bundled Node/uv
runtimes, the package install and test flow, config v2 and the contract
additions. It supersedes the `Target::Stdio` line under "Local model"
(env values move to the keychain; a `Package` target is added). Their
processes run only while the app is signed in (PHASE3.md "When a child
runs").
PHASE3.md §10 adds packages that serve HTTP themselves: no bridge, the
child gets `PORT`, mcpwarp waits for it to listen, finds the MCP path and
points the relay route at `http://127.0.0.1:<port><path>`; the route
follows the child through `ProcessManager::subscribe_targets` and is
marked down (503 + `Retry-After`, no connection to the port) whenever the
child isn't up. A fixed port another program holds is refused before
anything starts. Such a child listens without auth like it would when run
by hand; the public path still goes only through the relay's exact
`Host` match.
