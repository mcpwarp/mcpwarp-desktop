#!/usr/bin/env bash
# What a release needs for in-app updates (docs/RELEASING.md, "In-app
# updates"). For the release workflow; every command also runs locally. Each
# problem is printed as an ::error:: line, then the exit status is 1.
#
#   scripts/updates.sh marker <program> <NSS|MSI|DEB|APP>
#       the bundler wrote this bundle type into the program
#   scripts/updates.sh sums <bundle dir> <version>
#       prints the sha256 of each release file there, under its release name
#   scripts/updates.sh compare <dir> <sums dir> <file name>...
#       each file in <dir> has the sha256 the lists in <sums dir> give it
#   scripts/updates.sh pubkey
#       tauri.conf.json has an update key, asks this repository's latest
#       release, and takes only files signed for the version announced
#   scripts/updates.sh sign <dir> <version>
#       writes <file>.sig for each update file, with the key and password in
#       TAURI_SIGNING_PRIVATE_KEY and TAURI_SIGNING_PRIVATE_KEY_PASSWORD
#   scripts/updates.sh verify <dir> <version>
#       each update file is signed for this version by the key the app trusts
#   scripts/updates.sh manifest <dir> <version> <latest.json>
#       writes latest.json, which installed apps read
#
# TAURI_CONF picks another tauri.conf.json.
set -euo pipefail

# Entry in latest.json, then the file mcpwarp_<version>_<suffix>. The app
# only links to the .msi and .deb, but needs their entries to see a release.
updates="darwin-aarch64-app aarch64.app.tar.gz
windows-x86_64-nsis x64-setup.exe
windows-aarch64-nsis arm64-setup.exe
windows-x86_64-msi x64_en-US.msi
windows-aarch64-msi arm64_en-US.msi
linux-x86_64-appimage amd64.AppImage
linux-aarch64-appimage aarch64.AppImage
linux-x86_64-deb amd64.deb
linux-aarch64-deb arm64.deb"

usage() {
  sed -n '6,24s/^# \{0,1\}//p' "$0" >&2
  exit 2
}
fail() {
  echo "::error::$1" >&2
  exit 1
}
sha256() {
  if command -v sha256sum >/dev/null; then sha256sum <"$1"; else shasum -a 256 <"$1"; fi | cut -d' ' -f1
}

repo=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
conf=${TAURI_CONF:-$repo/src-tauri/tauri.conf.json}
releases=https://github.com/${GITHUB_REPOSITORY:-mcpwarp/mcpwarp-desktop}/releases

# Writes the public key to the file $1, as minisign reads it.
write_pubkey() {
  local key
  key=$(jq -r '.plugins.updater.pubkey // ""' "$conf")
  [ -n "$key" ] || fail "plugins.updater.pubkey in $conf is empty: put the public update key there"
  if ! base64 -d <<<"$key" >"$1" 2>/dev/null || ! head -1 "$1" | grep -q '^untrusted comment: minisign public key'; then
    fail "plugins.updater.pubkey in $conf is not a public update key"
  fi
}

pubkey() {
  local endpoint="$releases/latest/download/latest.json"
  write_pubkey "$work/pub"
  jq -e --arg url "$endpoint" '.plugins.updater.endpoints == [$url]' "$conf" >/dev/null \
    || fail "plugins.updater.endpoints in $conf must be exactly $endpoint"
  jq -e '.plugins.updater.requireSignedVersion == true' "$conf" >/dev/null \
    || fail "plugins.updater.requireSignedVersion in $conf must be true"
  echo "update key, endpoint and signed versions: as they should be"
}

marker() {
  local found
  [ -f "$1" ] || fail "no program at $1"
  found=$(LC_ALL=C grep -a -o '__TAURI_BUNDLE_TYPE_VAR_[A-Z]*' "$1" | sort -u | tr '\n' ' ') || true
  [ "$found" = "__TAURI_BUNDLE_TYPE_VAR_$2 " ] || fail "$1: expected bundle type $2, found ${found:-none}"
  echo "$1: bundle type $2"
}

sums() {
  local file name
  for file in "$1"/dmg/*.dmg "$1"/macos/*.app.tar.gz "$1"/nsis/*-setup.exe "$1"/msi/*.msi "$1"/deb/*.deb "$1"/appimage/*.AppImage; do
    [ -f "$file" ] || continue
    name=${file##*/}
    # tauri-action adds the version and the architecture when it uploads it.
    case "$name" in *.app.tar.gz) name="mcpwarp_$2_aarch64.app.tar.gz" ;; esac
    echo "$(sha256 "$file")  $name"
  done
}

compare() {
  local dir=$1 lists=$2 bad=0 name want got
  shift 2
  for name in "$@"; do
    want=$(find "$lists" -type f -exec cat {} + | awk -v n="$name" '$2 == n { print $1 }' | sort -u)
    if [ -z "$want" ]; then
      echo "::error::$name: no checksum from the build"; bad=1
    elif [ ! -f "$dir/$name" ]; then
      echo "::error::$name: missing"; bad=1
    else
      got=$(sha256 "$dir/$name")
      if [ "$got" = "$want" ]; then
        echo "$name: sha256 $got, as built"
      else
        echo "::error::$name: sha256 $got, the build made $(tr '\n' ' ' <<<"$want")"; bad=1
      fi
    fi
  done
  return "$bad"
}

sign() {
  local file
  if [ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ] || [ -z "${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" ]; then
    fail "TAURI_SIGNING_PRIVATE_KEY or TAURI_SIGNING_PRIVATE_KEY_PASSWORD is empty (release environment secrets)"
  fi
  while read -r _ suffix; do
    file="$1/mcpwarp_$2_$suffix"
    [ -f "$file" ] || fail "${file##*/}: missing"
    "$repo/node_modules/.bin/tauri" signer sign --app-version "$2" "$file" </dev/null >/dev/null \
      || fail "${file##*/}: signing failed"
    echo "signed ${file##*/}"
  done <<<"$updates"
}

verify() {
  local bad=0 file name comment
  command -v minisign >/dev/null || fail "minisign is not installed, so no signature was checked"
  write_pubkey "$work/pub"
  while read -r _ suffix; do
    name="mcpwarp_$2_$suffix"
    file="$1/$name"
    if [ ! -f "$file" ] || [ ! -s "$file.sig" ]; then
      echo "::error::$name: the file or its signature is missing"; bad=1
    elif ! base64 -d <"$file.sig" >"$work/sig" 2>/dev/null \
      || ! comment=$(minisign -QVm "$file" -x "$work/sig" -p "$work/pub" </dev/null); then
      echo "::error::$name: not signed by the key in tauri.conf.json, or changed since"; bad=1
    elif [ "${comment##*$'\t'}" != "version:$2" ]; then
      echo "::error::$name: not signed for version $2 ($comment)"; bad=1
    else
      echo "$name: signature and version $2"
    fi
  done <<<"$updates"
  return "$bad"
}

manifest() {
  local file name base="$releases/download/v$2"
  while read -r target suffix; do
    name="mcpwarp_$2_$suffix"
    file="$1/$name.sig"
    [ -s "$file" ] || fail "$name: no signature, so no $target in latest.json"
    jq -n --arg target "$target" --arg url "$base/$name" --arg signature "$(cat "$file")" \
      '{($target): {$signature, $url}}'
  done <<<"$updates" >"$work/platforms"
  jq -s --arg version "$2" --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    '{$version, pub_date: $date, platforms: add}' "$work/platforms" >"$3"
  jq -e '.platforms | length == 9' "$3" >/dev/null || fail "latest.json doesn't have nine platforms"
  echo "latest.json: version $2, $(jq -r '.platforms | keys | join(", ")' "$3")"
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

command=${1:-}
[ $# -eq 0 ] || shift
case "$command:$#" in
  marker:2 | sums:2 | sign:2 | verify:2 | manifest:3) "$command" "$@" ;;
  compare:[3-9] | compare:[1-9][0-9]) compare "$@" ;;
  pubkey:0) pubkey ;;
  *) usage ;;
esac
