# Nix / NixOS package using static musl binaries on Linux (zero dynamic-linker patching required)
# and native Mach-O binaries on macOS:
#   nix profile install "github:BeeGass/purr?dir=packaging/nix"
#   nix run "github:BeeGass/purr?dir=packaging/nix" -- doctor
{ lib, stdenvNoCC, fetchurl, installShellFiles }:

let
  version = "0.2.0";
  sources = {
    x86_64-linux = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-linux-x86_64-musl.tar.gz";
      sha256 = "6baaad6b1eb3419454d0828e5cd17c15a65e1ebd72cd4d64ebb652b248643d14"; # PIN:purr-linux-x86_64-musl.tar.gz
    };
    aarch64-linux = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-linux-aarch64-musl.tar.gz";
      sha256 = "8e0a161cdd75c147534f89a2719b9dee66b9759abfaf3c164cb4df24cd06ee9d"; # PIN:purr-linux-aarch64-musl.tar.gz
    };
    aarch64-darwin = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-macos-arm64.tar.gz";
      sha256 = "98f9656852b79eec5a94123b0f286470635deebc32ea30794d1c6fc87db5b059"; # PIN:purr-macos-arm64.tar.gz
    };
    x86_64-darwin = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-macos-x86_64.tar.gz";
      sha256 = "0d80f3d978c3325391ed9df062829d26d5fdf6224fdccd5c3e96ad7efaf3a40b"; # PIN:purr-macos-x86_64.tar.gz
    };
  };
  selected = sources.${stdenvNoCC.hostPlatform.system}
    or (throw "Unsupported system for prebuilt purr: ${stdenvNoCC.hostPlatform.system}");
in
stdenvNoCC.mkDerivation {
  pname = "purr";
  inherit version;

  src = fetchurl selected;

  nativeBuildInputs = [ installShellFiles ];

  installPhase = ''
    runHook preInstall
    install -Dm755 purr "$out/bin/purr"
    if [ -f purr-daemon ]; then
      install -Dm755 purr-daemon "$out/bin/purr-daemon"
    fi
    if [ -f man/purr.1 ]; then
      installManPage man/purr.1
    fi
    if [ -d completions ]; then
      installShellCompletion --cmd purr \
        --bash completions/purr.bash \
        --zsh completions/_purr \
        --fish completions/purr.fish
    fi
    if [ -d systemd ]; then
      install -Dm644 systemd/purr.service "$out/lib/systemd/system/purr.service"
      install -Dm644 systemd/purr-ctld.service "$out/lib/systemd/system/purr-ctld.service"
      install -Dm644 systemd/purr-node.service "$out/lib/systemd/system/purr-node.service"
      install -Dm644 systemd/purr-login.service "$out/lib/systemd/system/purr-login.service"
    fi
    runHook postInstall
  '';

  meta = {
    description = "Small, fast workload manager compatible with Slurm commands";
    homepage = "https://github.com/BeeGass/purr";
    license = lib.licenses.mit;
    mainProgram = "purr";
    platforms = builtins.attrNames sources;
  };
}
