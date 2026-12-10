# Releasing mcpwarp

Installers come from `.github/workflows/release.yml` (tauri-action). A tag
push puts them in a **draft** GitHub release; nothing is published until
someone presses Publish on the draft.

| Platform | Installer | Runner |
|---|---|---|
| macOS arm64 | `.dmg` (and the `.app` inside it) | `macos-latest` |
| Windows x64 | NSIS `-setup.exe` and `.msi` | `windows-latest` |
| Linux x64 | `mcpwarp_<v>_amd64.deb` and `mcpwarp_<v>_amd64.AppImage` | `ubuntu-22.04` |
| Linux arm64 | `mcpwarp_<v>_arm64.deb` and `mcpwarp_<v>_aarch64.AppImage` (expected names, from Tauri's naming; not yet confirmed by a run) | `ubuntu-22.04-arm` |

**No macOS x86_64 build yet** (docs/PHASE3.md §9, decision 4): Intel Macs
are left out until users ask, and there is no universal build. Adding one
is a matrix row (`x86_64-apple-darwin`, `macos-latest`; the rows are in the
`prepare` job's "Build matrix" step), a `darwin-x64` stage in
`scripts/runtimes.mjs` and the lock, and a `darwin-x64` option in the
workflow's `platforms` input.

**No Windows arm64 build yet.** Its runtimes are in the script and the lock
(`win32-arm64`), so it is a matrix row away (`aarch64-pc-windows-msvc`, a
Windows arm64 runner, `nsis,msi`). Until then `platforms=win32-arm64`
fails in `prepare` with "nothing to build".

**Linux glibc floor: 2.35, x64 and arm64 alike.** The app binary links
against the glibc of the runner that builds it (`ubuntu-22.04` and
`ubuntu-22.04-arm`), so the floor moves with those images: switching the
release job to a newer Ubuntu raises it, and when GitHub retires 22.04 the
floor goes up with whatever replaces it. The bundled tools need less (Node
24's Linux builds and uv's aarch64 build: glibc 2.28).

## Cutting a release

1. Bump the version in `src-tauri/tauri.conf.json`, `package.json` and
   `[workspace.package]` in `Cargo.toml` (`src-tauri` inherits it). They
   must agree; the release fails otherwise.
2. Merge to `main`, tag that commit `v<version>` and push the tag:
   `git tag v0.2.0 && git push origin v0.2.0`.
3. The `prepare` job checks that the tag is exactly `v` + that version,
   then creates the draft release `v<version>` (or reuses it on a re-run).
   Every build uploads into that one draft.
4. Go through the checklist below, then publish the draft. Publishing is
   what announces it: running apps (with "Check for updates" on) show
   "Update available" within a day.

A manual run (**Actions → release → Run workflow**) builds from any branch,
unsigned, and keeps each build's installers as the workflow artifact
`bundles-<stage>` (e.g. `bundles-linux-arm64`) for 3 days; it never
creates or touches a release. Use it to try the pipeline without a tag.
**platforms** picks the builds: `all` (the default), a whole OS (`linux`,
`win32`) or one stage (`linux-arm64`, `linux-x64`, `win32-arm64`,
`win32-x64`, `darwin-arm64`). A choice with no build row fails in
`prepare`. With **signed** ticked it is a signed dry run instead (below).

```sh
gh workflow run release.yml --ref <branch> -f platforms=linux-arm64
gh run download <run-id> -n bundles-linux-arm64   # the installers land in deb/ and appimage/
```

Each build runs `pnpm runtimes --target <triple>` first (downloads Node and
uv and checks them against `scripts/runtimes.lock.json`; a checksum
mismatch fails the build), then `tauri build`, whose `beforeBuildCommand`
runs `pnpm runtimes && pnpm build` again (a no-op on a staged tree, except
re-signing on macOS).

### Signed dry run

A manual run with **signed** ticked builds macOS arm64 alone (leave
**platforms** at `all` or pick `darwin-arm64`; anything else fails), in the
`release` environment, signed, notarized and stapled exactly as on a tag
(app and DMG), but without a release: the draft step and the release asset
swap are skipped, and the DMG is kept as the workflow artifact
`signed-dmg` for 3 days. Use it to get notarization working without
burning version tags. Unlike a tag run it fails, instead of building
unsigned, when the signing secrets or a complete notarization set don't
reach the job, and it keeps the DMG only once notarized. Run it from
`main`, after adding the branch rule `main` to the environment (see
Secrets):

```sh
gh workflow run release.yml --ref main -f signed=true
gh run list -w release.yml -L 1 --json databaseId -q '.[0].databaseId'   # the run id
gh run download <run-id> -n signed-dmg   # the DMG lands in the current directory
```

On a Mac, for the downloaded DMG:

```sh
xcrun stapler validate mcpwarp_<v>_aarch64.dmg
spctl -a -vv -t open --context context:primary-signature mcpwarp_<v>_aarch64.dmg
```

`stapler validate` says "The validate action worked!", and `spctl` prints
`mcpwarp_<v>_aarch64.dmg: accepted` with `source=Notarized Developer ID`
on the next line. Then mount it and check the app the same way as in the
checklist below.

### After the build: checklist

- **macOS**, on a clean Mac (no Node, no Python, never ran a dev build):
  open the DMG, drag to Applications, start it. Signed builds:
  `spctl -a -vv /Applications/mcpwarp.app` says "accepted, source=Notarized
  Developer ID"; `codesign --verify --deep --strict` passes;
  `codesign -d --entitlements - /Applications/mcpwarp.app/Contents/Resources/runtimes/node/bin/node`
  shows allow-jit and no get-task-allow. Add a package server
  (`@modelcontextprotocol/server-everything`) and see it work.
- **Windows**: install the NSIS `-setup.exe` on one machine (or VM) and the
  `.msi` on another, from an account whose profile path has a space if you
  can. The app starts, a package server works, no console window ever
  flashes, Quit leaves no `node.exe`/`uv.exe` behind (Task Manager).
- **Linux** (Ubuntu 22.04 or newer): `sudo apt install ./mcpwarp_<v>_amd64.deb`,
  start it from the menu; separately `chmod +x mcpwarp_<v>_amd64.AppImage`
  and run it. A package server works in both; Quit leaves no `node`/`uv`.
  The same on an arm64 machine with `mcpwarp_<v>_arm64.deb` and
  `mcpwarp_<v>_aarch64.AppImage`.

## ws-mixer version

`ws-mixer` 0.2.1 and `ws-mixer-mcpwarp` 0.1.1 come from crates.io, set in
`[workspace.dependencies]` of the root `Cargo.toml`; `Cargo.lock` pins the
exact versions and checksums. To bump them, after the new versions are
published:

```sh
# edit the two versions in Cargo.toml, then
cargo update -p ws-mixer -p ws-mixer-mcpwarp
cargo test --workspace
cargo tree --workspace -i aws-lc-rs --target all  # must match nothing
```

To try an unreleased ws-mixer change, point both crates at a local
checkout with a `[patch.crates-io]` override in `.cargo/config.toml` in
this repo (ignored by git; relative paths resolve from the repo root), or
temporarily in the root `Cargo.toml` (never committed):

```toml
[patch.crates-io]
ws-mixer = { path = "../ws-mixer-rust" }
ws-mixer-mcpwarp = { path = "../ws-mixer-rust/ws-mixer-mcpwarp" }
```

The patched version must still satisfy the requirement in `Cargo.toml`.
CI and releases always build the crates.io versions.

## Secrets

Where they live:

| Name | Kind | Where | Used by |
|---|---|---|---|
| `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_TEAM_ID`, `APPLE_API_ISSUER`, `APPLE_API_KEY`, `APPLE_API_KEY_P8` (or `APPLE_ID`, `APPLE_PASSWORD` instead of the API key) | secrets | Settings → Environments → **`release`** → Environment secrets | `release.yml`, tag runs and signed dry runs |

The `release` environment has "Deployment branches and tags" set to
**Selected**, with the rule tag `v*` (add required reviewers too if you
want a human gate). The build job uses that environment on tag pushes and
signed dry runs; other manual runs don't, and build unsigned. Before the
first signed dry run, add the branch rule `main` once: Settings →
Environments → `release` → Deployment branches and tags → Add deployment
branch or tag rule → Ref type: Branch, `main`.

GitHub documents environments, environment secrets and deployment branch
rules in private repositories as needing GitHub Pro, Team or Enterprise.
The `mcpwarp` org is on Free and this repository is private, so until it
is public or the plan changes it is unverified whether the environment's
secrets reach the job at all, and the ref rules are no real boundary. The
first signed dry run is the test: it fails with an error when the signing
secrets don't arrive.

`GITHUB_TOKEN` is the workflow's own (`contents: write` for the release).

**Apple** (Developer ID, outside the App Store; needs a paid Apple
Developer Program membership):

- `APPLE_CERTIFICATE` / `APPLE_CERTIFICATE_PASSWORD`: a **Developer ID
  Application** certificate (only the Account Holder can create one). Xcode
  → Settings → Accounts → Manage Certificates → + → Developer ID
  Application, or on developer.apple.com → Certificates with a CSR from
  Keychain Access. Then in Keychain Access, under My Certificates, export
  the certificate *with its private key* as `.p12` with a password, and
  store `base64 -i cert.p12 | pbcopy` as the secret and the password as
  the other one.
- `APPLE_SIGNING_IDENTITY`: the certificate's name as
  `security find-identity -v -p codesigning` prints it, e.g.
  `Developer ID Application: Example Ltd (TEAMID1234)`.
- `APPLE_TEAM_ID`: developer.apple.com → Account → Membership details →
  Team ID (also the part in parentheses in the identity).

Notarization uses an **App Store Connect API key** (a team key, revocable,
not tied to a personal password):

- `APPLE_API_ISSUER`: App Store Connect → Users and Access → Integrations →
  App Store Connect API → Team Keys, the Issuer ID above the table.
- `APPLE_API_KEY`: the key's Key ID in that table. Create the key with
  **Developer** access.
- `APPLE_API_KEY_P8`: the contents of the `AuthKey_<KeyID>.p8` file
  (`gh secret set APPLE_API_KEY_P8 --env release < AuthKey_<KeyID>.p8`).
  Apple lets you download it once; the signing step writes it to
  `$RUNNER_TEMP` and exports `APPLE_API_KEY_PATH` for Tauri.

Fallback, used only when the three API key secrets are not all set:
`APPLE_ID` (the Apple account email) and `APPLE_PASSWORD` (an
**app-specific password**, account.apple.com → Sign-In and Security →
App-Specific Passwords), with `APPLE_TEAM_ID`.

### Unsigned without the secrets

The secrets are set in `mcpwarp/mcpwarp-desktop`'s `release` environment,
so tag runs sign and notarize. Without the secrets a tag run builds
unsigned (a signed dry run fails instead). Not by tauri-action itself:
the Tauri CLI reads the `APPLE_*` variables with `var_os`, so a variable
that is set but empty (what
`${{ secrets.X }}` gives when X doesn't exist) counts as set, and Tauri
would run `codesign -s ""` or try to notarize with empty credentials. So
the workflow never puts the secrets in `env:` directly; its "Signing
secrets" step exports only the ones that are non-empty, and only when both
`APPLE_CERTIFICATE` and `APPLE_SIGNING_IDENTITY` are there. Without them
Tauri finds no identity and skips signing and notarization. With them but
without a complete notarization set (`APPLE_API_ISSUER`/`APPLE_API_KEY`/
`APPLE_API_KEY_P8`, or `APPLE_ID`/`APPLE_PASSWORD`/`APPLE_TEAM_ID`), a tag
run's app is signed but not notarized (a warning in the log).

An unsigned macOS build opens only after the user allows it in System
Settings → Privacy & Security; fine for testing, not for users.

### macOS signing order

Tauri signs the app bundle, its main binary and frameworks, but never files
under `Resources` (docs/PHASE3.md §3, "macOS signing and notarization"), and
`node` must lose upstream's `get-task-allow` for notarization. So, inside
out:

1. **Import the certificate** into a temporary keychain (workflow step,
   before anything signs; the `.p12` is deleted when the step ends and the
   keychain at the end of the job).
2. **`scripts/sign-runtimes.sh`**, run by `pnpm runtimes` when
   `APPLE_SIGNING_IDENTITY` is set: `node` with `src-tauri/Entitlements.plist`
   (JIT), `uv` and `uvx`, hardened runtime and a secure timestamp.
3. **`tauri build`** signs the main binary and the `.app` (whose seal covers
   the signed runtimes), builds the DMG.
4. **Notarize** (Tauri, with the App Store Connect API key, or
   `APPLE_ID`/`APPLE_PASSWORD`/`APPLE_TEAM_ID`) and staple the `.app`.
5. **Notarize the DMG** (workflow step "Notarize the DMG"): Tauri leaves
   the DMG itself unnotarized, so Gatekeeper would reject the download
   (`spctl -t open`: "Unnotarized Developer ID") even though the app inside
   passes. The step submits it with `notarytool` and staples it; on a tag
   "Replace the release DMG" then swaps it for the release asset
   tauri-action uploaded, on a signed dry run "Keep the DMG" uploads it as
   the workflow artifact.

### Windows signing

Not configured; installers are unsigned and SmartScreen warns on first
run. When it is: a certificate thumbprint or a `signCommand` (e.g. Azure
Trusted Signing) under `bundle.windows` in a new `tauri.windows.conf.json`, its
secrets in the `release` environment, exported in the commented placeholder
step of `release.yml`. The bundled `node.exe`/`uv.exe` need no re-signing
(upstream-signed; Windows doesn't check nested executables).

## CI

`.github/workflows/ci.yml` runs on pushes to `main`, on pull requests,
nightly and on demand: lints and tests on all three platforms, then stages
the runtimes and runs them (`MCPWARP_RUNTIMES_TEST=1`; Windows under a
profile path with a space). The npm/PyPI package test
(`MCPWARP_PACKAGES_TEST=1`) runs nightly, or from **Run workflow** with
"packages test" ticked.

Action versions are pinned by commit SHA (with the tag in a comment);
Dependabot (`.github/dependabot.yml`) proposes bumps weekly.
`dtolnay/rust-toolchain` has no release tags, so its pin is a commit of its
`stable` branch, bumped by hand.
