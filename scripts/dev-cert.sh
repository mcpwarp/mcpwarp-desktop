#!/usr/bin/env bash
# Creates a self-signed code-signing identity "mcpwarp dev" for
# scripts/dev-runner.sh (`pnpm dev:signed`). Signing debug builds with it gives
# them a stable designated requirement, so the keychain's "Always Allow" for
# the io.mcpwarp.desktop secrets survives rebuilds. Idempotent; dev only.
#
#   scripts/dev-cert.sh
#
# The identity lives in its own keychain, not the login keychain: codesign can
# only use an imported private key without a GUI prompt after
# `security set-key-partition-list`, which needs the keychain's password. For
# this throwaway keychain that password is the constant below; for the login
# keychain it would be your login password.
set -euo pipefail

name="mcpwarp dev"
keychain="$HOME/Library/Keychains/mcpwarp-dev.keychain-db"
keychain_pass="mcpwarp-dev"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "dev-cert: macOS only; nothing to do"
  exit 0
fi

if [ ! -f "$keychain" ]; then
  security create-keychain -p "$keychain_pass" "$keychain"
  echo "dev-cert: created $keychain"
fi
# No auto-lock timeout; it still locks at logout, dev-runner.sh unlocks it.
security set-keychain-settings "$keychain"
security unlock-keychain -p "$keychain_pass" "$keychain"

# codesign only finds identities in keychains on the user search list.
search_list=()
while IFS= read -r kc; do
  kc=${kc#"${kc%%[![:space:]]*}"}
  kc=${kc#\"}
  kc=${kc%\"}
  [ -n "$kc" ] && search_list+=("$kc")
done < <(security list-keychains -d user)
in_list=0
for kc in "${search_list[@]}"; do
  [ "$kc" = "$keychain" ] && in_list=1
done
if [ "$in_list" = 0 ]; then
  security list-keychains -d user -s "${search_list[@]}" "$keychain"
  echo "dev-cert: added $keychain to the keychain search list"
fi

if security find-certificate -c "$name" "$keychain" >/dev/null 2>&1; then
  echo "dev-cert: \"$name\" already exists in $keychain; leaving it alone"
else
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  pass=$(openssl rand -hex 16)

  cat >"$tmp/cert.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $name
[ext]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
subjectKeyIdentifier = hash
EOF

  openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 3650 \
    -config "$tmp/cert.cnf" -keyout "$tmp/key.pem" -out "$tmp/cert.pem" 2>/dev/null
  # Legacy PKCS#12 algorithms: `security import` rejects OpenSSL 3's defaults.
  openssl pkcs12 -export -inkey "$tmp/key.pem" -in "$tmp/cert.pem" \
    -name "$name" -out "$tmp/id.p12" -passout "pass:$pass" \
    -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1

  security import "$tmp/id.p12" -k "$keychain" -f pkcs12 -P "$pass" -T /usr/bin/codesign
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
    -k "$keychain_pass" "$keychain" >/dev/null
  echo "dev-cert: created \"$name\" in $keychain"
fi

# Optional: trusting it for code signing only makes it show up as "valid" in
# `security find-identity -v`. macOS asks for your password in a dialog; if
# you cancel, signing still works.
if ! security find-identity -v -p codesigning | grep -q "\"$name\""; then
  echo "dev-cert: marking \"$name\" trusted for code signing (macOS will ask for your password; cancel is fine)"
  tmp_pem=$(mktemp)
  security find-certificate -c "$name" -p "$keychain" >"$tmp_pem"
  if ! security add-trusted-cert -r trustRoot -p codeSign -k "$keychain" "$tmp_pem"; then
    echo "dev-cert: trust step skipped; the identity stays CSSMERR_TP_NOT_TRUSTED, which codesign accepts"
  fi
  rm -f "$tmp_pem"
fi

echo
echo "Verify with:"
echo "  security find-identity -v -p codesigning     # lists \"$name\" if trusted"
echo "  security find-identity -p codesigning \"$keychain\""
echo "Then run: pnpm dev:signed"
