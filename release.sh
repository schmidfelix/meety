#!/usr/bin/env bash
# Releases the version in Cargo.toml: test, build, sign, publish on GitHub, update the cask.
#
#   ./release.sh --dry-run   build and check everything, publish and change nothing
#   ./release.sh             release; safe to run again after it was interrupted
#
# Runs locally because the signing certificate only exists on this Mac.
set -euo pipefail
cd "$(dirname "$0")"

dry=
case "$*" in
  "") ;;
  --dry-run) dry=1 ;;
  *) echo "Usage: ./release.sh [--dry-run]" >&2; exit 2 ;;
esac

repo=schmidfelix/meety
cask=Casks/meety.rb
zip=target/release-zip/Meety.zip
version=$(sed -n '/^\[package\]/,/^\[dep/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "No usable version in Cargo.toml: '$version'" >&2; exit 1; }
tag=v$version

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

die() { echo "Error: $*" >&2; exit 1; }
# A dry run reports what would stop a release and carries on.
require() { if [ -n "$dry" ]; then echo "Would stop here: $*" >&2; else die "$*"; fi; }

# Prints the cask with the given version and checksum.
cask_with() { sed -e "s/^  version \".*\"/  version \"$1\"/" -e "s/^  sha256 \".*\"/  sha256 \"$2\"/" "$cask"; }

# Unpacks a zip the way a user gets it and checks what Homebrew and macOS rely on.
check_zip() {
  local app=$tmp/unpacked/Meety.app
  rm -rf "$tmp/unpacked"
  ditto -x -k "$1" "$tmp/unpacked"
  codesign --verify --deep --strict "$app" || die "The signature does not survive the zip."
  # Not grep -q: it closes the pipe early, and pipefail turns that into a failure.
  codesign -dvv "$app" 2>&1 | grep '^Authority=Apple Development' >/dev/null ||
    die "Not signed with Apple Development. An ad hoc signature loses the calendar permission on every update."
  [ "$(plutil -extract CFBundleShortVersionString raw "$app/Contents/Info.plist")" = "$version" ] ||
    die "The app does not carry version $version."
  local key file
  for key in CFBundleIconName CFBundleIconFile; do
    [ "$(plutil -extract "$key" raw "$app/Contents/Info.plist")" = Meety ] || die "Info.plist does not name the icon ($key)."
  done
  # The first is for macOS 26 and later, the second for older systems.
  for file in Assets.car Meety.icns; do
    [ -s "$app/Contents/Resources/$file" ] || die "The icon is missing in the app ($file)."
  done
}

[ "$(git branch --show-current)" = main ] || require "not on main."
[ -z "$(git status --porcelain)" ] || require "uncommitted changes."
gh auth status --hostname github.com >/dev/null 2>&1 || require "gh is not logged in, run: gh auth login"
if git fetch --quiet --tags origin; then
  git merge-base --is-ancestor origin/main HEAD || require "origin/main has commits that are missing here, pull first."
else
  require "git fetch failed."
fi

# The published file is final: a second build has a different checksum, so a rerun picks up from the file.
state=$(gh release list --repo "$repo" --limit 1000 --json tagName,isDraft \
  --jq ".[] | select(.tagName == \"$tag\") | if .isDraft then \"draft\" else \"published\" end") ||
  { require "cannot read the releases on GitHub."; state=; }

if [ "$state" = published ]; then
  echo "$tag is already published, using its file."
  git diff --quiet "$tag" HEAD -- . ":!$cask" ||
    echo "Note: there are changes since $tag. Raise the version in Cargo.toml to release them." >&2
  gh release download "$tag" --repo "$repo" --pattern Meety.zip --dir "$tmp"
  zip=$tmp/Meety.zip
  check_zip "$zip"
else
  if git rev-parse --quiet --verify "refs/tags/$tag" >/dev/null; then
    [ "$(git rev-parse "$tag^{commit}")" = "$(git rev-parse HEAD)" ] ||
      require "$tag exists on another commit. Raise the version, or delete the tag if it was never published."
  fi
  before=$(git status --porcelain)
  nix develop -c cargo test --locked
  nix develop -c ./bundle.sh
  [ "$(git status --porcelain)" = "$before" ] || die "The build changed files in the repository."
  mkdir -p "$(dirname "$zip")"
  rm -f "$zip"
  ditto -c -k --keepParent target/bundle/Meety.app "$zip"
  check_zip "$zip"
fi

sha=$(shasum -a 256 "$zip" | cut -d' ' -f1)
cask_with "$version" "$sha" >"$tmp/meety.rb"
if ! grep -q "^  version \"$version\"$" "$tmp/meety.rb" || ! grep -q "^  sha256 \"$sha\"$" "$tmp/meety.rb"; then
  die "Cannot find version and sha256 in $cask."
fi

if [ -n "$dry" ]; then
  echo "Dry run for $tag, nothing was published or changed."
  echo "File: $zip ($(du -h "$zip" | cut -f1 | tr -d ' '))"
  diff -u "$cask" "$tmp/meety.rb" || true
  exit
fi

if [ "$state" != published ]; then
  git rev-parse --quiet --verify "refs/tags/$tag" >/dev/null || git tag -a "$tag" -m "Meety $version"
  git push --atomic origin main "$tag"
  # A draft first, so a release never appears without its file.
  [ "$state" = draft ] ||
    gh release create "$tag" --repo "$repo" --verify-tag --draft --title "Meety $version" --generate-notes
  gh release upload "$tag" "$zip" --repo "$repo" --clobber
  gh release edit "$tag" --repo "$repo" --draft=false --latest
fi

if ! cmp -s "$tmp/meety.rb" "$cask"; then
  cat "$tmp/meety.rb" >"$cask"
  git commit --quiet -m "Update cask to $version" -- "$cask" ||
    { git restore "$cask"; die "The cask commit failed. Run ./release.sh again."; }
fi
git push origin main
echo "Released $tag. Update with: brew update && brew upgrade --cask meety"
