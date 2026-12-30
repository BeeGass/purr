# brew tap beegass/purr https://github.com/BeeGass/purr
# brew install beegass/purr/purr        (the short name is another program)
class Purr < Formula
  desc "Small, fast workload manager with the commands of Slurm"
  homepage "https://github.com/BeeGass/purr"
  url "https://github.com/BeeGass/purr/archive/refs/tags/v0.1.0.tar.gz"
  sha256 "21f4798b19607b84017a5af19042e6245d56ed57b2f008bdd3be3a7ed595a376"
  license "MIT"
  head "https://github.com/BeeGass/purr.git", branch: "main"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args(path: "crates/purr"), "--bin", "purr"
    man1.install "packaging/man/purr.1"
    generate_completions_from_executable(bin/"purr", "completions")
  end

  # On a Mac this is the way to a cluster of Linux machines, see docs/installation.md. The commands
  # of Slurm are not installed under their own names: `purr links DIRECTORY` makes links to them.
  service do
    run [opt_bin/"purr", "login"]
    keep_alive true
    log_path var/"log/purr.log"
    error_log_path var/"log/purr.log"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/purr version")
    assert_match "purr check", shell_output("#{bin}/purr check --help")
  end
end
