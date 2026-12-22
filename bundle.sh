#!/usr/bin/env bash
# Builds target/bundle/Meety.app. Usage: nix develop -c ./bundle.sh
set -euo pipefail
cd "$(dirname "$0")"
# The icon is compiled by actool, which only comes with Xcode. The Nix shell has an xcrun of its own that knows no Xcode.
with_xcode() { env -u DEVELOPER_DIR -u SDKROOT PATH="/usr/bin:$PATH" "$@"; }
with_xcode xcrun -f actool >/dev/null 2>&1 || {
  echo "Xcode is needed to build the icon. Install it, open it once and run: sudo xcode-select -s /Applications/Xcode.app" >&2
  exit 1
}
rev=$(sed -n 's/^rune = .*rev = "\([0-9a-f]*\)".*/\1/p' Cargo.toml)
[ -x target/tools/bin/rune ] || cargo install --git https://github.com/anomalyco/rune --rev "$rev" --root target/tools rune-cli
cargo build --release
mkdir -p target/bundle-bin
cp -f target/release/meety target/bundle-bin/meety
# Nix links libiconv from /nix/store; the app should still start after the store is cleaned up.
iconv=$(otool -L target/bundle-bin/meety | awk '/\/nix\/store\/.*libiconv/ {print $1}')
[ -z "$iconv" ] || install_name_tool -change "$iconv" /usr/lib/libiconv.2.dylib target/bundle-bin/meety
if otool -L target/bundle-bin/meety | grep -q "^\s*/nix/store"; then
  echo "The program still depends on the Nix store." >&2
  exit 1
fi
# With a fixed identity, macOS recognizes the app after every build and keeps its permissions.
identity=${APPLE_SIGN_IDENTITY:-$(security find-identity -v -p codesigning | awk '/"Apple Development/ {print $2; exit}')}
[ -n "$identity" ] || echo "No signing identity found, the app is signed ad hoc." >&2
with_xcode target/tools/bin/rune bundle --sign-identity "${identity:--}" --entitlements entitlements.plist --bin-path target/bundle-bin/meety
