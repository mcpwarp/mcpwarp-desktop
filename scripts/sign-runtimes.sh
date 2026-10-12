#!/bin/sh
# Re-signs the staged macOS runtimes with our Developer ID before `tauri build`
# (docs/PHASE3.md §3, "macOS signing and notarization"). Tauri's bundler signs
# the app, its main binary, frameworks and externalBin, but not Mach-O files
# under Resources, so node/uv must be signed here, inside out, first.
#
#   scripts/sign-runtimes.sh <stage dir>     e.g. src-tauri/runtimes/darwin-arm64
#
# A no-op unless APPLE_SIGNING_IDENTITY is set (local unsigned builds).
set -eu

stage=${1:?usage: sign-runtimes.sh <stage dir>}

if [ -z "${APPLE_SIGNING_IDENTITY:-}" ]; then
  echo "sign-runtimes: APPLE_SIGNING_IDENTITY not set; leaving the runtimes unsigned by us"
  exit 0
fi
if [ "$(uname -s)" != "Darwin" ]; then
  echo "sign-runtimes: not on macOS; nothing to sign"
  exit 0
fi

entitlements="$(cd "$(dirname "$0")/.." && pwd)/src-tauri/Entitlements.plist"

# node: drops upstream's get-task-allow (notarization rejects it), keeps JIT.
codesign --force --options runtime --timestamp \
  --entitlements "$entitlements" \
  --sign "$APPLE_SIGNING_IDENTITY" "$stage/node/bin/node"

# uv/uvx: one identity and a secure timestamp on every nested binary.
for bin in "$stage/uv/uv" "$stage/uv/uvx"; do
  codesign --force --options runtime --timestamp \
    --sign "$APPLE_SIGNING_IDENTITY" "$bin"
done

for bin in "$stage/node/bin/node" "$stage/uv/uv" "$stage/uv/uvx"; do
  codesign --verify --strict --verbose=1 "$bin"
done
