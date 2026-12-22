#!/usr/bin/env bash
# Baut target/bundle/Meety.app. Aufruf: nix develop -c ./bundle.sh
set -euo pipefail
cd "$(dirname "$0")"
rev=$(sed -n 's/^rune = .*rev = "\([0-9a-f]*\)".*/\1/p' Cargo.toml)
[ -x target/tools/bin/rune ] || cargo install --git https://github.com/anomalyco/rune --rev "$rev" --root target/tools rune-cli
cargo build --release
mkdir -p target/bundle-bin
cp -f target/release/meety target/bundle-bin/meety
# Nix linkt libiconv aus /nix/store; die App soll auch nach dem Aufräumen des Stores starten.
iconv=$(otool -L target/bundle-bin/meety | awk '/\/nix\/store\/.*libiconv/ {print $1}')
[ -z "$iconv" ] || install_name_tool -change "$iconv" /usr/lib/libiconv.2.dylib target/bundle-bin/meety
if otool -L target/bundle-bin/meety | grep -q "^\s*/nix/store"; then
  echo "Das Programm hängt noch am Nix-Store." >&2
  exit 1
fi
# Mit fester Identität erkennt macOS die App nach jedem Neubau wieder und behält ihre Berechtigungen.
identity=${APPLE_SIGN_IDENTITY:-$(security find-identity -v -p codesigning | awk '/"Apple Development/ {print $2; exit}')}
[ -n "$identity" ] || echo "Keine Signaturidentität gefunden, die App wird ad hoc signiert." >&2
target/tools/bin/rune bundle --sign-identity "${identity:--}" --entitlements entitlements.plist --bin-path target/bundle-bin/meety
