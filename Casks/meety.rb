# frozen_string_literal: true

cask "meety" do
  # release.sh writes these two lines. 0.0.0 means: nothing released yet.
  version "0.3.0"
  sha256 "6fb666d7ca742e06549fdceee11527e08dead1dac471c59da99cf80b58eb33a5"

  url "https://github.com/schmidfelix/meety/releases/download/v#{version}/Meety.zip"
  name "Meety"
  desc "Searchable meeting notes from Hex transcripts"
  homepage "https://github.com/schmidfelix/meety"

  depends_on arch: :arm64
  depends_on macos: :sonoma

  app "Meety.app"

  uninstall quit: "de.felix-schmid.meety"

  # No zap on purpose: ~/Library/Application Support/Meety holds the meetings, and nix-darwin
  # with cleanup = "zap" would remove them together with an undeclared cask.
end
