# frozen_string_literal: true

# The repository is private, so the release file needs a login. `gh` brings its own; no token passes through here.
# Homebrew loads the installed copy of this file on its own, so the class has to live in it.
class MeetyReleaseDownload < CurlDownloadStrategy
  def fetch(timeout: nil)
    return if cached_location.exist?

    # nix-darwin runs Homebrew without the user's profile in PATH.
    profile = "/etc/profiles/per-user/#{ENV.fetch("USER")}/bin"
    gh = which("gh", PATH.new(ORIGINAL_PATHS, HOMEBREW_PREFIX/"bin", profile))
    raise "Meety is downloaded with the GitHub CLI: install `gh` and run `gh auth login`." unless gh

    ohai "Downloading #{url}"
    cached_location.dirname.mkpath
    repo, tag, file = url.match(%r{\Ahttps://github\.com/([^/]+/[^/]+)/releases/download/([^/]+)/([^/]+)\z}).captures
    system_command!(gh, args:    ["release", "download", tag, "--repo", repo, "--pattern", file,
                                  "--output", temporary_path, "--clobber"],
                        timeout:)
    temporary_path.rename(cached_location)
    create_symlink_to_cached_download(cached_location)
  end

  private

  # The default asks GitHub for the file name, which fails without a login.
  def resolved_basename = parse_basename(url)
end

cask "meety" do
  # release.sh writes these two lines. 0.0.0 means: nothing released yet.
  version "0.0.0"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"

  url "https://github.com/schmidfelix/meety/releases/download/v#{version}/Meety.zip",
      using: MeetyReleaseDownload
  name "Meety"
  desc "Searchable meeting notes from Hex transcripts"
  homepage "https://github.com/schmidfelix/meety"

  depends_on arch: :arm64
  depends_on macos: :sonoma

  app "Meety.app"

  uninstall quit: "de.felix-schmid.meety"

  # Includes the database with all meetings and edits. Only runs with --zap.
  zap trash: [
    "~/Library/Application Support/Meety",
    "~/Library/Caches/de.felix-schmid.meety",
    "~/Library/HTTPStorages/de.felix-schmid.meety",
    "~/Library/Preferences/de.felix-schmid.meety.plist",
    "~/Library/Saved Application State/de.felix-schmid.meety.savedState",
  ]
end
