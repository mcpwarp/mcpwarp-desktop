#!/usr/bin/env bash
# Cargo wrapper for `tauri dev --runner` (`pnpm dev:signed`): signs the debug
# binary with a stable identity (an "Apple Development" certificate, else the
# "mcpwarp dev" one from scripts/dev-cert.sh), so the keychain's "Always Allow"
# survives rebuilds.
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

# An Apple-issued identity carries a team ID, so keychain items the app creates
# get a stable `teamid:` partition and rebuilds do not prompt. The self-signed
# one has none, and the login keychain then partitions by per-build cdhash.
# MCPWARP_SIGN_IDENTITY (name or hash) wins over both.
identity=""
id_name=""
if [ -n "${MCPWARP_SIGN_IDENTITY:-}" ]; then
  identity=$MCPWARP_SIGN_IDENTITY
  id_name=$identity
else
  line=$(security find-identity -v -p codesigning | grep -F -m 1 '"Apple Development:' || true)
  if [ -n "$line" ]; then
    identity=$(echo "$line" | awk '{ print $2 }')
    id_name=${line#*\"}
    id_name=${id_name%\"*}
  elif [ -f "$keychain" ]; then
    # Non-interactive; a locked keychain would otherwise stall codesign on a prompt.
    security unlock-keychain -p "$keychain_pass" "$keychain" 2>/dev/null ||
      echo "dev-runner: could not unlock $keychain; re-run scripts/dev-cert.sh" >&2
    identity=$(security find-identity -p codesigning "$keychain" |
      awk -v n="\"$name\"" 'index($0, n) { print $2; exit }')
    id_name=$name
  fi
fi
if [ -z "$identity" ]; then
  echo "dev-runner: no \"Apple Development\" or \"$name\" identity; see README (keychain prompt). Building unsigned." >&2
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

# Rebuilding overwrites the binary in place; if the previous instance is still
# shutting down, macOS sees a running process whose executable changed and
# prompts for the keychain password. So stop old instances from this repo's
# target dir (any profile or triple) first: SIGTERM, then SIGKILL after 6 s.
stop_old_instances() {
  local target_dir="${CARGO_TARGET_DIR:-$(cd "$(dirname "$0")/.." && pwd)/target}"
  local pids pid exe alive left
  pids=$(pgrep -x mcpwarp || true)
  alive=()
  for pid in $pids; do
    exe=$(ps -o comm= -p "$pid" 2>/dev/null || true)
    case "$exe" in
      "$target_dir"/*) alive+=("$pid") ;;
    esac
  done
  [ ${#alive[@]} -gt 0 ] || return 0

  echo "dev-runner: stopping previous instance (${alive[*]})" >&2
  kill -TERM "${alive[@]}" 2>/dev/null || true
  for _ in $(seq 30); do
    left=()
    for pid in "${alive[@]}"; do
      ! kill -0 "$pid" 2>/dev/null || left+=("$pid")
    done
    [ ${#left[@]} -gt 0 ] || return 0
    sleep 0.2
  done
  kill -KILL "${left[@]}" 2>/dev/null || true
}
[ "$sub" != "run" ] || stop_old_instances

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
echo "dev-runner: signed $bin with \"$id_name\"" >&2

[ "$sub" = "run" ] || exit 0
exec "$bin" ${app_args[@]+"${app_args[@]}"}
