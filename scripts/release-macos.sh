#!/bin/bash
# Build, sign, package and notarize the macOS release asset.
#
#   scripts/release-macos.sh [out-dir]
#
# Produces <out-dir>/munim-computer-use-macos-universal.zip (default out-dir:
# a new temp dir, printed at the end), ready to attach to the draft release.
#
# Notarization: a bare command-line binary cannot be stapled, so Gatekeeper
# looks its ticket up online on first run. Notarizing does not change the
# binary, so the zip's SHA-256 is the same before and after. It matters for
# people who download the zip in a browser (quarantined); npx downloads are not
# quarantined, and MT Code notarizes its own bundle.
#
# Environment:
#   SIGN_IDENTITY   codesign identity (default: the Munim Developer ID)
#   NOTARY_PROFILE  notarytool keychain profile (default: mtcode-notary;
#                   create one with `xcrun notarytool store-credentials`)
#   SKIP_NOTARIZE=1 build and sign only
set -euo pipefail

SIGN_IDENTITY="${SIGN_IDENTITY:-Developer ID Application: Sheehan Munim (6T5J6U2UVT)}"
NOTARY_PROFILE="${NOTARY_PROFILE:-mtcode-notary}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-$(mktemp -d "${TMPDIR:-/tmp}/munim-computer-use-macos.XXXX")}"
mkdir -p "$OUT"
ZIP="$OUT/munim-computer-use-macos-universal.zip"

cd "$ROOT/macos"
swift build -c release --arch arm64 --arch x86_64
BIN_DIR="$(swift build -c release --arch arm64 --arch x86_64 --show-bin-path)"
BIN="$BIN_DIR/munim-computer-use"
# This lipo takes one arch per -verify_arch call.
for arch in arm64 x86_64; do lipo "$BIN" -verify_arch "$arch"; done

codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" "$BIN"
codesign --verify --strict --verbose=2 "$BIN"

VERSION="$(sed -n 's/^let serverVersion = "\(.*\)"/\1/p' Sources/main.swift)"
REPORTED="$(printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"release","version":"0"}}}' \
  | "$BIN" 2>/dev/null | head -1 \
  | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>{try{process.stdout.write(JSON.parse(s).result.serverInfo.version)}catch{}})')"
if [ "$REPORTED" != "$VERSION" ]; then
  echo "error: binary reports version '$REPORTED', main.swift says '$VERSION'" >&2
  exit 1
fi

# ditto keeps the signature intact; the binary sits at the zip root.
rm -f "$ZIP"
(cd "$BIN_DIR" && ditto -c -k --sequesterRsrc munim-computer-use "$ZIP")

if [ "${SKIP_NOTARIZE:-0}" != "1" ]; then
  # --wait returns non-zero unless Apple accepts the submission.
  xcrun notarytool submit "$ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
fi

echo "version: $VERSION"
echo "zip:     $ZIP"
echo "sha256:  $(shasum -a 256 "$ZIP" | cut -d' ' -f1)"
