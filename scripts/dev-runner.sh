#!/usr/bin/env bash
# Cargo wrapper for `tauri dev --runner` (`pnpm dev:signed`): signs the debug
# binary with the stable "mcpwarp dev" identity from scripts/dev-cert.sh, so
# the keychain's "Always Allow" survives rebuilds.
#
# tauri-cli 2 runs `<runner> run <cargo args> --color always -- <app args>` in
# src-tauri/ and treats that process as the app (it kills it on rebuild). So
# for `run` this builds, signs, then execs the binary in place of cargo run.
# Without the identity, jq, or macOS it is a plain pass-through to cargo.
set -euo pipefail

name="mcpwarp dev"
keychain="$HOME/Library/Keychains/mcpwarp-dev.keychain-db"
keychain_pass="mcpwarp-dev"

[ "$(uname -s)" = "Darwin" ] || exec cargo "$@"

sub=${1:-}
if [ "$sub" != "run" ] && [ "$sub" != "build" ]; then
  exec cargo "$@"
fi

identity=""
if [ -f "$keychain" ]; then
  # Non-interactive; a locked keychain would otherwise stall codesign on a prompt.
  security unlock-keychain -p "$keychain_pass" "$keychain" 2>/dev/null ||
    echo "dev-runner: could not unlock $keychain; re-run scripts/dev-cert.sh" >&2
  identity=$(security find-identity -p codesigning "$keychain" |
    awk -v n="\"$name\"" 'index($0, n) { print $2; exit }')
fi
if [ -z "$identity" ]; then
  echo "dev-runner: no \"$name\" identity; run scripts/dev-cert.sh once. Building unsigned." >&2
  exec cargo "$@"
fi
if ! command -v jq >/dev/null 2>&1; then
  echo "dev-runner: jq not found; building unsigned." >&2
  exec cargo "$@"
fi

shift
cargo_args=()
app_args=()
while [ $# -gt 0 ]; do
  if [ "$1" = "--" ]; then
    shift
    app_args=("$@")
    break
  fi
  cargo_args+=("$1")
  shift
done

# The JSON artifact stream gives the binary path, whatever the target dir,
# profile or --target triple; diagnostics still render to stderr.
set +e
bin=$(cargo build ${cargo_args[@]+"${cargo_args[@]}"} --message-format=json-render-diagnostics |
  jq -r 'select(.reason == "compiler-artifact" and .executable != null
    and (.target.kind | index("bin"))) | .executable' | tail -n 1)
status=$?
set -e
[ "$status" -eq 0 ] || exit "$status"

if [ -z "$bin" ]; then
  echo "dev-runner: cargo reported no binary; nothing signed" >&2
  [ "$sub" = "build" ] && exit 0
  exit 1
fi

codesign --force --sign "$identity" --timestamp=none "$bin" 2>/dev/null
echo "dev-runner: signed $bin with \"$name\"" >&2

[ "$sub" = "run" ] || exit 0
exec "$bin" ${app_args[@]+"${app_args[@]}"}
