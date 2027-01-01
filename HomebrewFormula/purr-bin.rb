# Instant prebuilt binary formula for macOS (arm64, x86_64) and Linux (x86_64, aarch64):
#   brew tap beegass/purr https://github.com/BeeGass/purr
#   brew install beegass/purr/purr-bin
class PurrBin < Formula
  desc "Small, fast workload manager with the commands of Slurm (prebuilt binary)"
  homepage "https://github.com/BeeGass/purr"
  version "0.2.2"
  license "MIT"

  conflicts_with "purr", because: "both install `purr` binaries"

  on_macos do
    on_arm do
      url "https://github.com/BeeGass/purr/releases/download/v0.2.2/purr-0.2.2-macos-arm64.tar.gz"
      sha256 "e5122ad94c9fb53103b4ebb98d8f1c3314b47c8e6fbd76cfb5ec5b78f4022e52" # PIN:purr-macos-arm64.tar.gz
    end
    on_intel do
      url "https://github.com/BeeGass/purr/releases/download/v0.2.2/purr-0.2.2-macos-x86_64.tar.gz"
      sha256 "645e1c80f3584a5721dfbfb6412ca920ca9c614038dbafd8246ad32f5f451fe5" # PIN:purr-macos-x86_64.tar.gz
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/BeeGass/purr/releases/download/v0.2.2/purr-0.2.2-linux-aarch64.tar.gz"
      sha256 "890a8d7bb4c985ff07a81145f8f5624bc46ee763dd36ba083bafd4c856ccded9" # PIN:purr-linux-aarch64.tar.gz
    end
    on_intel do
      url "https://github.com/BeeGass/purr/releases/download/v0.2.2/purr-0.2.2-linux-x86_64.tar.gz"
      sha256 "0e1cc88b39c3650b6dc0ffdd80942b3027440eac8bbba512516f19b168ef9500" # PIN:purr-linux-x86_64.tar.gz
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
