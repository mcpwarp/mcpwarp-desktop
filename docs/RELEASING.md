# Releasing mcpwarp

Installers come from `.github/workflows/release.yml` (tauri-action). A tag
push puts them in a **draft** GitHub release; nothing is published until
someone presses Publish on the draft.

| Platform | Installer | Runner |
|---|---|---|
| macOS arm64 | `.dmg` (and the `.app` inside it) | `macos-latest` |
| Windows x64 | NSIS `-setup.exe` and `.msi` | `windows-latest` |
| Linux x64 | `.deb` and `.AppImage` | `ubuntu-22.04` |

**No macOS x86_64 build yet** (docs/PHASE3.md §9, decision 4): Intel Macs
are left out until users ask, and there is no universal build. Adding one
is a matrix row (`x86_64-apple-darwin`, `macos-latest`) plus a `darwin-x64`
stage in `scripts/runtimes.mjs`, the lock and `tauri.macos.conf.json`.

**Linux glibc floor: 2.35.** The app binary links against the glibc of the
runner that builds it (`ubuntu-22.04`), so the floor moves with that image:
switching the release job to a newer Ubuntu raises it, and when GitHub
retires 22.04 the floor goes up with whatever replaces it.

## Cutting a release

1. Bump the version in `src-tauri/tauri.conf.json`, `package.json` and
   `[workspace.package]` in `Cargo.toml` (`src-tauri` inherits it). They
   must agree; the release fails otherwise.
2. Merge to `main`, tag that commit `v<version>` and push the tag:
   `git tag v0.2.0 && git push origin v0.2.0`.
3. The `prepare` job checks that the tag is exactly `v` + that version and
   that `ws-mixer.ref` holds a commit SHA, then creates the draft release
   `v<version>` (or reuses it on a re-run). The three builds upload into
   that one draft.
4. Go through the checklist below, then publish the draft.

A manual run (**Actions → release → Run workflow**) builds all three from
any branch, always unsigned, and keeps the installers as workflow artifacts
on the run page; it never creates or touches a release. Use it to try the
pipeline without a tag.

Each build runs `pnpm runtimes --target <triple>` first (downloads Node and
uv and checks them against `scripts/runtimes.lock.json`; a checksum
mismatch fails the build), then `tauri build`, whose `beforeBuildCommand`
runs `pnpm runtimes && pnpm build` again (a no-op on a staged tree, except
re-signing on macOS).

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

## ws-mixer version

`mcpwarp/ws-mixer-rust` is a path dependency: `ws-mixer` from
`../ws-mixer-rust` and `ws-mixer-mcpwarp` from
`../ws-mixer-rust/ws-mixer-mcpwarp`, both from the same checkout; both
workflows check it out next to this repo. Releases build against the commit
in **`ws-mixer.ref`** (one 40-character SHA, committed here), never a
branch; the release fails if the file is missing or holds anything else. To
bump it, after the ws-mixer commit is pushed:

```sh
git -C ../ws-mixer-rust rev-parse HEAD > ws-mixer.ref
cargo test --workspace   # against that checkout
git add ws-mixer.ref     # and commit with the change that needs it
```

CI uses the repository variable `WS_MIXER_REF` when it is set (to try a
ws-mixer branch before pinning it), else `ws-mixer.ref`, else the default
branch.

## Secrets and variables

Where they live:

| Name | Kind | Where | Used by |
|---|---|---|---|
| `WS_MIXER_TOKEN` | secret | Settings → Secrets and variables → Actions → Repository secrets | `ci.yml`, `release.yml` |
| `WS_MIXER_REF` | variable | Settings → Secrets and variables → Actions → Variables | `ci.yml` only |
| `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` | secrets | Settings → Environments → **`release`** → Environment secrets | `release.yml`, tag runs only |

Create the `release` environment with "Deployment branches and tags" set
to **Selected**, rule: tag `v*`, so nothing but a version tag can read the
Apple secrets (add required reviewers too if you want a human gate). The
build job uses that environment only on tag pushes; manual runs don't, and
build unsigned.

`GITHUB_TOKEN` is the workflow's own (`contents: write` for the release).

**`WS_MIXER_TOKEN`**, while ws-mixer-rust is private: a fine-grained
personal access token (Settings → Developer settings → Personal access
tokens → Fine-grained tokens). Resource owner: `mcpwarp`; repository
access: **Only select repositories → `ws-mixer-rust`**; repository
permissions: **Contents: Read-only** (Metadata read-only comes with it);
an expiry (90 days, say) and a calendar reminder to rotate it. The org may
have to approve fine-grained tokens first. Delete the secret once the repo
is public.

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
- `APPLE_ID`: the Apple account email used for notarization.
- `APPLE_PASSWORD`: an **app-specific password** for that account
  (account.apple.com → Sign-In and Security → App-Specific Passwords), not
  the account password.
- `APPLE_TEAM_ID`: developer.apple.com → Account → Membership details →
  Team ID (also the part in parentheses in the identity).

Tauri also notarizes with an App Store Connect API key (`APPLE_API_ISSUER`,
`APPLE_API_KEY`, `APPLE_API_KEY_PATH`), which avoids a personal account's
password. It is not wired into the workflow; adding it means writing the
`.p8` to a file in the signing step and exporting those three instead.

### Unsigned until the secrets exist

Signing is not configured yet, and the workflow builds unsigned without
the secrets. Not by tauri-action itself: the Tauri CLI reads the `APPLE_*`
variables with `var_os`, so a variable that is set but empty (what
`${{ secrets.X }}` gives when X doesn't exist) counts as set, and Tauri
would run `codesign -s ""` or try to notarize with empty credentials. So
the workflow never puts the secrets in `env:` directly; its "Signing
secrets" step exports only the ones that are non-empty, and only when both
`APPLE_CERTIFICATE` and `APPLE_SIGNING_IDENTITY` are there. Without them
Tauri finds no identity and skips signing and notarization. With them but
without all three of `APPLE_ID`/`APPLE_PASSWORD`/`APPLE_TEAM_ID`, the app is
signed but not notarized (a warning in the log).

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
4. **Notarize** (Tauri, with `APPLE_ID`/`APPLE_PASSWORD`/`APPLE_TEAM_ID`)
   and staple.

### Windows signing

Not configured; installers are unsigned and SmartScreen warns on first
run. When it is: a certificate thumbprint or a `signCommand` (e.g. Azure
Trusted Signing) under `bundle.windows` in `tauri.windows.conf.json`, its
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

**Pull requests from forks fail at the ws-mixer checkout** while
ws-mixer-rust is private: GitHub gives fork PRs no secrets, so
`WS_MIXER_TOKEN` is empty and the fallback `GITHUB_TOKEN` can't read
another private repo. That's expected until ws-mixer-rust is public; run
such a PR's branch from this repo instead.

Action versions are pinned by commit SHA (with the tag in a comment);
Dependabot (`.github/dependabot.yml`) proposes bumps weekly.
`dtolnay/rust-toolchain` has no release tags, so its pin is a commit of its
`stable` branch, bumped by hand.
