class DirectoryOctopus < Formula
  desc "Retro-inspired dual-pane file manager"
  homepage "https://github.com/nicolasbauw/directory-octopus"
  # Binaire déjà compilé par la GitHub Action du dépôt (job "macos") et
  # attaché à la release GitHub du tag : pas construit ici.
  url "https://github.com/nicolasbauw/directory-octopus/releases/download/1.2.0/directory-octopus-1.2.0-macos-arm64.tar.gz"
  version "1.2.0"
  sha256 "a93ed32f81a1436d609d1a2d161a729c8f7b75a6ff04193113bd413941281382"
  license "MIT OR Apache-2.0"

  def install
    bin.install "directory-octopus"
    prefix.install "DirectoryOctopus.app" if OS.mac?
  end

  def caveats
    return unless OS.mac?

    <<~EOS
      Directory Octopus also installs as a macOS bundle
      (#{prefix}/DirectoryOctopus.app), for normal launching/pinning from
      the Dock or Launchpad — instead of the bare binary in #{bin}. To add
      it to Applications:

        ln -s "#{prefix}/DirectoryOctopus.app" /Applications/DirectoryOctopus.app

      This binary is downloaded pre-built (from the project's GitHub
      releases) rather than compiled here, and is unsigned. `brew` fetches
      it with curl, not Safari, so it is normally never quarantined — but
      if macOS still refuses to launch it ("cannot be opened because the
      developer cannot be verified", or on newer macOS "is damaged and
      can't be opened" for the very same reason), clear the flag by hand:

        xattr -d com.apple.quarantine "#{prefix}/DirectoryOctopus.app"
    EOS
  end

  test do
    # Pas de sous-commande "--version"/"--help" (voir src/main.rs) : lancer
    # le binaire sans argument ouvrirait une vraie fenêtre GUI, ce qu'un
    # `brew test` headless en CI ne peut pas faire. Seule vérification
    # possible ici : le binaire a bien été installé et est exécutable.
    assert_predicate bin/"directory-octopus", :exist?
    assert_predicate bin/"directory-octopus", :executable?
  end
end
