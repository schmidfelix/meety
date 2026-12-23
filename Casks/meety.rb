# frozen_string_literal: true

cask "meety" do
  # release.sh writes these two lines. 0.0.0 means: nothing released yet.
  version "0.2.0"
  sha256 "2804cec3402a7fba54bd8d560800fe4ef19819f41daba763ea8a0bc553fb8898"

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
