# Instant prebuilt binary formula for macOS (arm64, x86_64) and Linux (x86_64, aarch64):
#   brew tap beegass/purr https://github.com/BeeGass/purr
#   brew install beegass/purr/purr-bin
class PurrBin < Formula
  desc "Small, fast workload manager with the commands of Slurm (prebuilt binary)"
  homepage "https://github.com/BeeGass/purr"
  version "0.2.0"
  license "MIT"

  conflicts_with "purr", because: "both install `purr` binaries"

  on_macos do
    on_arm do
      url "https://github.com/BeeGass/purr/releases/download/v0.2.0/purr-0.2.0-macos-arm64.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # PIN:purr-macos-arm64.tar.gz
    end
    on_intel do
      url "https://github.com/BeeGass/purr/releases/download/v0.2.0/purr-0.2.0-macos-x86_64.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # PIN:purr-macos-x86_64.tar.gz
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/BeeGass/purr/releases/download/v0.2.0/purr-0.2.0-linux-aarch64.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # PIN:purr-linux-aarch64.tar.gz
    end
    on_intel do
      url "https://github.com/BeeGass/purr/releases/download/v0.2.0/purr-0.2.0-linux-x86_64.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # PIN:purr-linux-x86_64.tar.gz
    end
  end

  def install
    bin.install "purr"
    bin.install "purr-daemon" if File.exist?("purr-daemon")
    (lib/"purr").install Dir["lib/libpmi*.so"] if Dir.exist?("lib")
    man1.install "man/purr.1" if File.exist?("man/purr.1")
    if Dir.exist?("completions")
      bash_completion.install "completions/purr.bash" => "purr"
      zsh_completion.install "completions/_purr"
      fish_completion.install "completions/purr.fish"
    end
  end

  service do
    run [opt_bin/"purr", "login"]
    keep_alive true
    log_path var/"log/purr.log"
    error_log_path var/"log/purr.log"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/purr version")
    assert_match "readiness check", shell_output("#{bin}/purr doctor")
  end
end
