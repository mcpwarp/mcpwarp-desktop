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

Point the app at the dev environment with env overrides:

```sh
MCPWARP_AUTH_URL=https://auth.dev.mcpwarp.io \
MCPWARP_CONNECT_URL=wss://connect.dev.mcpwarp.io \
MCPWARP_WEB_URL=https://web.dev.mcpwarp.io \
pnpm tauri dev
```

`MCPWARP_AUTH_REALM` and `MCPWARP_AUTH_CLIENT_ID` are also honoured.

### Stop the keychain prompt on every rebuild (macOS)

`pnpm tauri dev` builds are ad-hoc signed, so each Rust rebuild gets a new
code identity and macOS asks again whether mcpwarp may use its keychain items.
To give dev builds a stable signature, run `scripts/dev-cert.sh` once. It
creates a self-signed "mcpwarp dev" identity in its own keychain
(`~/Library/Keychains/mcpwarp-dev.keychain-db`, added to the search list) and
asks for your password once, to trust the certificate (cancelling is fine).
From then on, run `pnpm dev:signed` instead of `pnpm tauri dev` and click
"Always Allow" once. Anything running as your user can sign with this identity,
so use it only for dev secrets.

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
