# frozen_string_literal: true

cask "meety" do
  # release.sh writes these two lines. 0.0.0 means: nothing released yet.
  version "0.2.1"
  sha256 "06eb320b0c862db1d323b641fe6023f967e47016ae8d9bd482fea80db48335b6"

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
