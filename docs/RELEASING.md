# Releasing mcpwarp

Installers come from `.github/workflows/release.yml` (tauri-action). A tag
push puts them in a **draft** GitHub release, checks that all of them are
there and adds a copy of each under a stable name; nothing is published
until someone presses Publish on the draft.

| Platform | Installer | Runner |
|---|---|---|
| macOS arm64 | `mcpwarp_<v>_aarch64.dmg` (and the `.app` inside it) | `macos-latest` |
| Windows x64 | `mcpwarp_<v>_x64-setup.exe` (NSIS) and `mcpwarp_<v>_x64_en-US.msi` | `windows-latest` |
| Windows arm64 | `mcpwarp_<v>_arm64-setup.exe` (NSIS) and `mcpwarp_<v>_arm64_en-US.msi` | `windows-11-arm` |
| Linux x64 | `mcpwarp_<v>_amd64.deb` and `mcpwarp_<v>_amd64.AppImage` | `ubuntu-22.04` |
| Linux arm64 | `mcpwarp_<v>_arm64.deb` and `mcpwarp_<v>_aarch64.AppImage` | `ubuntu-22.04-arm` |

**No macOS x86_64 build yet** (docs/PHASE3.md §9, decision 4): Intel Macs
are left out until users ask, and there is no universal build. Adding one
is a matrix row (`x86_64-apple-darwin`, `macos-latest`; the rows are in the
`prepare` job's "Build matrix" step), a `darwin-x64` stage in
`scripts/runtimes.mjs` and the lock, and a `darwin-x64` option in the
workflow's `platforms` input.

**Windows arm64 builds natively** on `windows-11-arm` (about 18 minutes;
the x64 build takes about 19 minutes).
ring's C code needs clang for this
target; the image has LLVM on `PATH`. The installers themselves are x86
NSIS / WiX 3 tools, run under emulation. Tauri's NSIS template checks no
architecture, so the arm64 `-setup.exe` installs on an x64 PC too, but the
app won't start there. The arm64 MSI is built with `-arch arm64` and is
expected to refuse an x64 PC (not yet verified). The x64 installers are
expected to install and run on Windows 11 on Arm, with the app and its
bundled Node/uv under x64 emulation (not yet tested). If the MSI ever
fails to build on arm64, set that row's `bundles` to `"nsis"` in the
"Build matrix" step.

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
4. Once every build has passed, the `finalize` job checks the draft and
   adds the stable-name copies (below). If a build fails, `finalize` is
   skipped; "Re-run failed jobs" runs it after the build passes.
5. Go through the checklist below, then publish the draft. Publishing is
   what announces it: running apps (with "Check for updates" on) show
   "Update available" within a day.

When you edit the draft through the API (`PATCH /repos/…/releases/<id>`,
e.g. to set the notes), always send `tag_name` in the same call. A PATCH
without it makes GitHub replace the draft's tag with `untagged-…`, and the
release is no longer for `v<version>` (this happened on v0.1.1 with a
body-only PATCH). To recover, PATCH again with `tag_name=v<version>`.
Check the `tag_name` field of the response, not the URL: a draft's
`html_url` always shows `untagged-…`. `prepare` finds its draft by tag
name, so a re-run while the draft has lost its tag creates a second draft.

A manual run (**Actions → release → Run workflow**) builds from any branch,
unsigned, and keeps each build's installers as the workflow artifact
`bundles-<stage>` (e.g. `bundles-linux-arm64`) for 3 days; it never
creates or touches a release. Use it to try the pipeline without a tag.
**platforms** picks the builds: `all` (the default), a whole OS (`linux`,
`win32`) or one stage (`linux-arm64`, `linux-x64`, `win32-arm64`,
`win32-x64`, `darwin-arm64`). With **signed** ticked it is a signed dry
run instead (below).

```sh
gh workflow run release.yml --ref <branch> -f platforms=linux-arm64
gh run download <run-id> -n bundles-linux-arm64   # the installers land in deb/ and appimage/
gh workflow run release.yml --ref <branch> -f platforms=win32-arm64
gh run download <run-id> -n bundles-win32-arm64   # nsis/ and msi/
```

Each build runs `pnpm runtimes --target <triple>` first (downloads Node and
uv and checks them against `scripts/runtimes.lock.json`; a checksum
mismatch fails the build), then `tauri build`, whose `beforeBuildCommand`
runs `pnpm runtimes && pnpm build && pnpm notices` (the runtimes step is a
no-op on a staged tree, except re-signing on macOS; for the notices see
"Third-party notices" below).

### Stable download names

`finalize` lists the draft's assets by release id and fails, naming every
missing file, unless all nine installers for the version are there:
`mcpwarp_<v>_aarch64.dmg`, `mcpwarp_<v>_x64-setup.exe`,
`mcpwarp_<v>_arm64-setup.exe`, `mcpwarp_<v>_x64_en-US.msi`,
`mcpwarp_<v>_arm64_en-US.msi`, `mcpwarp_<v>_amd64.deb`,
`mcpwarp_<v>_arm64.deb`, `mcpwarp_<v>_amd64.AppImage` and
`mcpwarp_<v>_aarch64.AppImage` (the list is `INSTALLERS` in the job). It
then uploads a copy of each with `_<v>` dropped from the name, replacing a
copy an earlier attempt left behind. Each download and each copy is
checked against the original's size always, and against its sha256 only
when GitHub reports a digest for that asset (for the copy it asks again by
id if the upload's answer has none); the log says which checks ran for
each file. A copy that fails these checks is deleted again. The release
stays a draft.

Re-running `finalize` is safe only while the release is a draft: replacing
a copy deletes it before the upload, which would break its download link
for a moment on a published release, so `finalize` checks the release by
id first, and again before replacing each copy, and fails without deleting
anything once it is no longer a draft.

Once someone publishes it, download buttons can link to fixed URLs that
follow the release GitHub marks as Latest (not a draft, not a
prerelease):

```
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_aarch64.dmg
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_x64-setup.exe
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_x64_en-US.msi
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_arm64-setup.exe
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_arm64_en-US.msi
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_amd64.deb
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_amd64.AppImage
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_arm64.deb
https://github.com/mcpwarp/mcpwarp-desktop/releases/latest/download/mcpwarp_aarch64.AppImage
```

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

- **finalize**: it must be green before you publish. If any job was
  re-run after `finalize` had succeeded, check that `finalize` ran again
  after the last build; otherwise the stable copies are from the earlier
  build.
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
  The same on a Windows 11 on Arm machine with the `arm64` installers
  (Task Manager's Architecture column shows `ARM64` for mcpwarp and
  `node.exe`).
- **Linux** (Ubuntu 22.04 or newer): `sudo apt install ./mcpwarp_<v>_amd64.deb`,
  start it from the menu; separately `chmod +x mcpwarp_<v>_amd64.AppImage`
  and run it. A package server works in both; Quit leaves no `node`/`uv`.
  The same on an arm64 machine with `mcpwarp_<v>_arm64.deb` and
  `mcpwarp_<v>_aarch64.AppImage`.
- **Program on this computer, macOS** (with Roblox Studio installed):
  - Choose `RobloxStudio.app`: StudioMCP is filled in, the confirmation shows
    its full path, and it goes Online. With a place open and "Enable Studio as
    MCP server" on, an MCP v1 and an MCP v2 client each list its tools and call
    `list_roblox_studios` through the public address.
  - An app with no MCP server inside asks for the path. A path with a space
    and one with an apostrophe work, chosen and typed.
  - Paste a setup with one server and one with several. Values stay hidden
    until Show; the key is in the keychain, not in `config.json`.
  - `--api-key=<YOUR_KEY>`, a missing file, a folder and a script that isn't
    executable are refused at Continue. `python` names the built-in Python.
  - Double-clicking Continue, with a short and a long command, only opens the
    confirmation (on Windows too).
  - With a command of 30 arguments, "More below ↓" shows and "Run and add" is
    off until the end is reached, by scrolling and by the button.
  - Keyboard and VoiceOver: focus starts on Back, and the warning is read.
    Pause, Remove and Quit leave no process.
  - A program server added by the previous release still starts.
- **Program on this computer, Windows** (the same with a user folder that has
  a space):
  - `cmd.exe /c %LOCALAPPDATA%\Roblox\mcp.bat` and
    `cmd.exe /c "cd /d %LOCALAPPDATA%\Roblox && .\mcp.bat"`, typed and pasted;
    `%LOCALAPPDATA%\Roblox\mcp.bat` typed alone; `mcp.bat` chosen (its folder
    is filled in). Each makes one real tool call through the public address.
  - A `.bat` in a folder with parentheses or `&` in its name works when
    chosen. Through `cmd /c` it may not: cmd reads those characters itself.
  - An `.exe` under `C:\Program Files` works; a `.py` and a `.txt` are
    refused; a missing `.bat` says "Couldn't find", not "Keeps stopping".
  - No console window flashes. Pause, Quit and killing mcpwarp leave no
    `cmd.exe` or StudioMCP in Task Manager.
- **Notices**: in one installer per OS, open `THIRD-PARTY-NOTICES.txt`
  (paths under "Third-party notices") and see that it lists the crates and
  the Node/uv versions of this build. The draft holds both
  `mcpwarp_<v>_amd64.AppImage.sources.txt` and
  `mcpwarp_<v>_aarch64.AppImage.sources.txt`, each naming the runtime
  commit and listing one line per package with a Launchpad link that opens.

## Third-party notices

Every installer carries `THIRD-PARTY-NOTICES.txt`, the same file on every
platform. `scripts/notices.mjs` (`pnpm notices`, run by the
`beforeBuildCommand` after the frontend build) writes it to
`src-tauri/notices/` (git-ignored except `.keep`, which the
`bundle.resources` entry `"notices/": "notices/"` needs to exist), from:

- `LICENSE` (mcpwarp's own licence);
- the staged runtimes' `runtimes.json` (Node and uv versions; Node's own
  `LICENSE` ships beside it in `runtimes/node/`, npm's bundled packages
  carry their own licence files). It fails when nothing is staged or the
  stage doesn't match `scripts/runtimes.lock.json`: run `pnpm runtimes`;
- `cargo about` with `about.toml`, narrowed to the crates.io crates
  `cargo tree` says the app links on the five release targets (no build
  dependencies, no proc macros; the workspace members, as `cargo metadata`
  lists them, are left out, and any git or path dependency fails the
  build): each licence text with the crates using it, the crates' `NOTICE`
  files, and for MPL-2.0 crates where their source is. Where cargo-about
  only has a licence's standard text, the crate's own licence file is used
  (`license-mit`, `LICENSE_MIT` and the like), or the licence its
  expression offers that its file actually is (brotli-decompressor's
  BSD-3-Clause, dunce's CC0-1.0). A crate whose licence files match neither
  fails; a crate with no licence file at all is listed under "standard
  text; the crate ships no licence file";
- Vite's `build.license` JSON (`.svelte-kit/output/client/.vite/license.json`,
  never copied into `build/`): the JavaScript actually bundled. It fails
  when that file is missing: run `pnpm build` first;
- fixed texts in `scripts/notices/`: uv's `LICENSE-MIT` (from the
  astral-sh/uv tag of the locked version), the Rust standard library note,
  the WebView2 SDK's `LICENSE.txt` (from the `Microsoft.Web.WebView2` NuGet
  package whose `WebView2LoaderStatic.lib` `webview2-com-sys` vendors, which
  Windows builds link statically), the AppImage section, the licences of
  the AppImage runtime (type2-runtime) and of squashfuse, mimalloc, musl
  and zstd inside it, and of AppImageKit (the AppImage's `AppRun.wrapped`),
  and in `common-licenses/` the texts the AppImage's Debian copyright files
  point at (`/usr/share/common-licenses/*`, from Ubuntu 22.04's base-files
  12ubuntu4.7); `sections.txt` lists the section titles.

`.gitattributes` checks out `*.sh` and everything under `scripts/notices/`
with LF on every platform: Windows runners check out with
`core.autocrlf=true`, and Git Bash can't run a script with CRLF lines (nor
match the section titles), and the licence texts stay byte-exact.

Where it lands: macOS `mcpwarp.app/Contents/Resources/notices/`; deb
`/usr/lib/mcpwarp/notices/`; AppImage `$APPDIR/usr/lib/mcpwarp/notices/`;
Windows `notices\` next to `mcpwarp.exe`. The release workflow checks it
(present, not empty, a `== … ==` line for every title in
`scripts/notices/sections.txt`, with `scripts/check-notices.sh`) in the
`.app`, in the deb and the AppImage,
and next to the built exe on Windows (the installers themselves are not
opened).

A local `pnpm tauri build` needs **cargo-about 0.9.3** exactly
(`cargo install cargo-about --locked --features cli --version 0.9.3`); the
release workflow installs it with `taiki-e/install-action`. `cargo build`,
`cargo test` and `tauri dev` don't need it or the file.

When `cargo about` fails with `failed to satisfy license requirements`, a
dependency brought a licence `about.toml` doesn't accept. Read the crate's
licence: add it to `accepted` only if it is permissive, otherwise drop or
replace the dependency. Don't add copyleft licences to make the build pass.

Update the fixed texts when what they describe changes: `uv-LICENSE-MIT`
when the locked uv version moves (`pnpm notices` fails until
`UV_LICENSE_VERSION` in `scripts/notices.mjs` names it; fetch
`LICENSE-MIT` at the new tag); the WebView2 licence when
`webview2-com-sys` changes version (it fails unless the app links exactly
the version `WEBVIEW2` names; compare the new crate's `.lib` files with
the NuGet package of the SDK it vendors and take its `LICENSE.txt`); the
AppImage texts when Tauri starts shipping another runtime build: the Linux
build fails until `expected_runtime` in `scripts/appimage-sources.sh` names
it. The texts describe type2-runtime `fedfad5`, which links libfuse 3.15.0
and squashfuse 0.5.2 (built by its scripts) and Alpine 3.21's mimalloc
2.1.7, musl 1.2.5, zstd 1.5.6 and zlib 1.3.2 (see its `src/runtime/Makefile`
and `scripts/`); check those for the new build, update `appimage.txt` and
the licence files, then `expected_runtime`. When a copyright file in the
AppImage refers to a `/usr/share/common-licenses/` text that
`common-licenses/` lacks, the Linux build fails too: add it from Ubuntu
22.04's base-files.

**AppImage sources list.** The AppImage (only it) carries shared
libraries, helper programs and data files from Ubuntu 22.04 packages that
linuxdeploy copies in (the sources list below has the exact set per
architecture), including GPL and LGPL ones (webkit2gtk, GTK, GLib,
libayatana-indicator, libjbig …). Their licences require that recipients
can get the corresponding source. The notices file says so, and each
release publishes, next to each AppImage, `<AppImage name>.sources.txt`.
Its header names the AppImage runtime build (`--appimage-version`, with the
size and sha256 of the runtime bytes; Tauri takes type2-runtime's moving
`continuous` build) and the sha256 of `AppRun.wrapped`; then one line per
Ubuntu binary package the AppImage takes files from, with its version,
source package, source version and
`https://launchpad.net/ubuntu/+source/<source>/<version>`. The Linux build
writes it with `scripts/appimage-sources.sh` from the extracted AppImage
and the runner's dpkg database (the same system linuxdeploy copied from).
Every file except our own, the AppImage plumbing, the copyright files and
the caches the GTK plugin generates must match, by name and the end of its
path, a file of exactly one package that isn't diverted (for a file right
in the AppImage's `usr/lib`, a match in the multiarch library folders wins;
a library link ldconfig made is followed to its file, only in those
folders); otherwise the step fails, naming the file and what to do. The
real guard on where a package came from is Launchpad: the step fails when
Launchpad doesn't list a package's source version in Ubuntu's primary
archive (a PPA or local build; so every link exists), and separately, asking
to re-run, when Launchpad doesn't answer. It also fails when `apt-cache
policy` names a plain `http(s)://` origin outside the Ubuntu archive for the
installed version; origins like the x64 runners' `mirror+file:` list are
not looked at. It fails when the runtime build isn't the one the texts
describe, and when a copyright file refers to a common-licenses text the
notices lack (above). Packages whose
copyright file isn't inside the AppImage get a warning in the log (their
source has it as `debian/copyright`). Tag runs upload the list into the
draft (`finalize` requires both; no stable-name copies), manual runs keep
it in `bundles-<stage>`.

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

In a public repository environments, their secrets and their deployment
branch and tag rules work on every GitHub plan. A signed dry run fails
with an error when the signing secrets don't reach the job.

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

`.github/workflows/ci.yml` runs on pushes to `main`, on every pull
request, nightly and on demand: lints and tests on all three platforms
(Linux, macOS, Windows), then stages the runtimes and runs them
(`MCPWARP_RUNTIMES_TEST=1`; Windows under a profile path with a space).
The npm/PyPI package test (`MCPWARP_PACKAGES_TEST=1`) and the real-SDK
end-to-end test (`MCPWARP_SDK_E2E=1`) run nightly, or from **Run
workflow** with the `packages_test` or `sdk_e2e` input ticked.

Action versions are pinned by commit SHA (with the tag in a comment);
Dependabot (`.github/dependabot.yml`) proposes bumps weekly.
`dtolnay/rust-toolchain` has no release tags, so its pin is a commit of its
`stable` branch, bumped by hand.
