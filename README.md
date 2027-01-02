# mcpwarp desktop

[![ci](https://github.com/mcpwarp/mcpwarp-desktop/actions/workflows/ci.yml/badge.svg)](https://github.com/mcpwarp/mcpwarp-desktop/actions/workflows/ci.yml)

Desktop app that gives local MCP servers a public, OAuth-protected URL
through the mcpwarp tunnel. Tauri 2 + Svelte 5, Rust core in-process.
See `docs/ARCHITECTURE.md` for the design.

## Layout

- `src/` – Svelte 5 UI (SvelteKit in SPA mode, runes only)
- `src-tauri/` – Tauri app (glue only)
- `crates/mcpwarp-core/` – auth, tunnel engine, relay, probe, config; no Tauri dependency

The transport crates, `ws-mixer` 0.2.1 and `ws-mixer-mcpwarp` 0.1.1 (the
mcpwarp layer), come from crates.io. To build against an unreleased
upstream change, use a local `[patch.crates-io]` override (see
`docs/RELEASING.md`).

## Prerequisites

Rust 1.92+, Node 24, pnpm 11. The Tauri CLI comes from `devDependencies`
(`pnpm tauri ...`); `cargo tauri` is not needed.

## Run

```sh
pnpm install
pnpm tauri dev
```

The app talks to the mcpwarp service at `auth.mcpwarp.io`,
`connect.mcpwarp.io` and `web.mcpwarp.io`. `MCPWARP_AUTH_URL`,
`MCPWARP_AUTH_REALM`, `MCPWARP_AUTH_CLIENT_ID`, `MCPWARP_CONNECT_URL` and
`MCPWARP_WEB_URL` override those endpoints.

The app asks GitHub whether a newer release is published: shortly after
launch, then once a day, or hourly while a check fails. The request is
unauthenticated (no token); GitHub sees the IP and the
`mcpwarp-desktop/<version>` user agent. Settings → "Check for updates" turns it off; see
`docs/ARCHITECTURE.md`, "Updates". Nothing is downloaded until the user
chooses to install. `MCPWARP_UPDATE_URL` points it at the `latest.json` of
another release, e.g. a pre-release
(`https://github.com/mcpwarp/mcpwarp-desktop/releases/download/v<version>/latest.json`);
its files must still be signed with the key in `tauri.conf.json`. On macOS a
`pnpm tauri dev` build shows the notice but only links to the release page; on
Windows and Linux it shows none.

### Stop the keychain prompt on every rebuild (macOS)

`pnpm tauri dev` builds are ad-hoc signed, so each Rust rebuild gets a new
code identity and macOS asks again whether mcpwarp may use its keychain items.
To give dev builds a stable signature, create a free Apple Development
certificate: Xcode → Settings → Accounts → add your Apple ID → Manage
Certificates → + → Apple Development. It carries a team ID, so keychain items
get a stable partition and rebuilds do not prompt. Then run `pnpm dev:signed`
instead of `pnpm tauri dev` and click "Always Allow" once. The runner picks the
first valid "Apple Development:" identity; set `MCPWARP_SIGN_IDENTITY` (a name
or hash) to choose another. If codesign says "unable to build chain to
self-signed root", import Apple's WWDR G3 intermediate:

```sh
curl -fsSLO https://www.apple.com/certificateauthority/AppleWWDRCAG3.cer
security import AppleWWDRCAG3.cer -k ~/Library/Keychains/login.keychain-db
```

Fallback: `scripts/dev-cert.sh` creates a self-signed "mcpwarp dev" identity in
its own keychain (`~/Library/Keychains/mcpwarp-dev.keychain-db`, added to the
search list) and asks for your password once, to trust the certificate
(cancelling is fine). It has no team ID, so the login keychain partitions by
per-build cdhash and you get one prompt per rebuild. A Rust rebuild while the
previous instance is still shutting down can also prompt, so the runner stops
the old instance before it builds. Anything running as your user can sign with
the self-signed identity, so use it only for dev secrets.

## Test and lint

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
pnpm build
pnpm check
pnpm test
```

The TLS stack must stay on rustls + ring. This must fail with "did not match any packages":

```sh
cargo tree --workspace -i aws-lc-rs --target all
```

## License

MIT; see `LICENSE`.
