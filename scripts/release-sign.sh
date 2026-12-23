#!/bin/sh
# release-sign.sh FILE: sign FILE with the Developer ID Application certificate (hardened runtime, secure timestamp,
# identifier anvil), notarize it with the App Store Connect API key and verify the result. release.yml runs it on
# macOS for main builds and milestones; any failure exits non-zero, so nothing is published. No entitlements: anvil
# needs none.
set -eu

fail() {
  echo "release-sign: $*" >&2
  exit 1
}

file=${1:?usage: release-sign.sh FILE}
[ -f "$file" ] || fail "$file is not a file"
for name in MACOS_CERT_P12 MACOS_CERT_PASSWORD ASC_API_KEY_P8 ASC_API_KEY_ID ASC_API_ISSUER_ID; do
  printenv "$name" | grep -q . || fail "$name is not set: the owner must give this repository the secret"
done

umask 077
dir=$(mktemp -d)
keychain=$dir/release.keychain-db
cleanup() {
  security delete-keychain "$keychain" > /dev/null 2>&1 || true
  rm -rf "$dir"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

password=$(openssl rand -hex 16)
security create-keychain -p "$password" "$keychain"
security set-keychain-settings -lut 3600 "$keychain"
security unlock-keychain -p "$password" "$keychain"
printf %s "$MACOS_CERT_P12" | base64 --decode > "$dir/cert.p12"
security import "$dir/cert.p12" -k "$keychain" -P "$MACOS_CERT_PASSWORD" -T /usr/bin/codesign > /dev/null
security set-key-partition-list -S apple-tool:,apple: -s -k "$password" "$keychain" > /dev/null
# codesign builds the certificate chain from the search list; deleting the keychain takes it off the list again.
# shellcheck disable=SC2046
security list-keychains -d user -s "$keychain" $(security list-keychains -d user | tr -d '"')

codesign --force --options runtime --timestamp --identifier anvil --keychain "$keychain" \
  --sign "Developer ID Application" "$file"

printf %s "$ASC_API_KEY_P8" | base64 --decode > "$dir/key.p8"
ditto -c -k --keepParent "$file" "$dir/anvil.zip"
answer=$(xcrun notarytool submit "$dir/anvil.zip" --key "$dir/key.p8" --key-id "$ASC_API_KEY_ID" \
  --issuer "$ASC_API_ISSUER_ID" --wait --timeout 30m --output-format json) || fail "notarytool failed: $answer"
printf '%s\n' "$answer"
printf '%s\n' "$answer" | grep -q '"status" *: *"Accepted"' || fail "the notarization was not accepted"

signature=$(codesign -d --verbose=2 "$file" 2>&1) || fail "$file has no readable signature: $signature"
printf '%s\n' "$signature"
printf '%s\n' "$signature" | grep -q '^Authority=Developer ID Application: ' || fail "$file is not signed by a Developer ID"
printf '%s\n' "$signature" | grep -q '^Identifier=anvil$' || fail "the identifier of $file is not anvil"
printf '%s\n' "$signature" | grep -q '^CodeDirectory .*flags=.*runtime' || fail "$file has no hardened runtime"
printf '%s\n' "$signature" | grep -q '^Timestamp=' || fail "$file has no secure timestamp"
codesign -v -R=notarized --check-notarization "$file"
spctl -a -vv -t install "$file"
