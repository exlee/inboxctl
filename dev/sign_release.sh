#!/usr/bin/env bash
set -euo pipefail

target="$(realpath -e "$1")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"

archive=apple-codesign-0.29.0-x86_64-unknown-linux-musl
curl -fsSL --retry 3 "https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign/0.29.0/$archive.tar.gz" -o rcodesign.tar.gz
echo 'dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002  rcodesign.tar.gz' | sha256sum -c -
tar -xzf rcodesign.tar.gz --strip-components=1 "$archive/rcodesign"

# Keychain Access exports can use legacy PKCS#12 encryption.
umask 077
printf '%s' "$APPLE_CERTIFICATE_P12_BASE64" | base64 -d |
  openssl pkcs12 -legacy -nodes -clcerts -passin env:APPLE_CERTIFICATE_PASSWORD -out identity.pem
mkdir private_keys
printf '%s' "$APPLE_NOTARY_KEY_P8_BASE64" | base64 -d > "private_keys/AuthKey_${APPLE_NOTARY_KEY_ID}.p8"
unset APPLE_CERTIFICATE_P12_BASE64 APPLE_CERTIFICATE_PASSWORD APPLE_NOTARY_KEY_P8_BASE64
umask 022

./rcodesign sign --for-notarization --pem-file identity.pem "$target"
./rcodesign notary-submit --api-issuer "$APPLE_NOTARY_ISSUER_ID" \
  --api-key "$APPLE_NOTARY_KEY_ID" --max-wait-seconds 2400 --staple "$target"
