# Nix / NixOS package using static musl binaries on Linux (zero dynamic-linker patching required)
# and native Mach-O binaries on macOS:
#   nix profile add "github:BeeGass/purr/main?dir=packaging/nix#purr"
#   nix run "github:BeeGass/purr/main?dir=packaging/nix" -- version
{ lib, stdenvNoCC, fetchurl, installShellFiles, coreutils }:

let
  version = "0.2.1";
  sources = {
    x86_64-linux = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-linux-x86_64-musl.tar.gz";
      sha256 = "cdd0bcb1ffda30415d2126aef7a5fb46fa4477eb383d55c8e056d47e28ec4fdb"; # PIN:purr-linux-x86_64-musl.tar.gz
    };
    aarch64-linux = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-linux-aarch64-musl.tar.gz";
      sha256 = "bfbcdd6b5b507b8320f60e48337aedb54060ef1393dbff9f270a87846ae496bf"; # PIN:purr-linux-aarch64-musl.tar.gz
    };
    aarch64-darwin = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-macos-arm64.tar.gz";
      sha256 = "363e8f523f40050109870404d8ae6725969c11d71d6c093692b3237482be33ad"; # PIN:purr-macos-arm64.tar.gz
    };
    x86_64-darwin = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-macos-x86_64.tar.gz";
      sha256 = "dff5ba72c307aaee71f4b9a94d146140cf7770f687d9361b4a7a1122ca219ee8"; # PIN:purr-macos-x86_64.tar.gz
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
      for unit in purr purr-ctld purr-node purr-login; do
        path="$out/lib/systemd/system/$unit.service"
        install -Dm644 "systemd/$unit.service" "$path"
        substituteInPlace "$path" \
          --replace-fail 'ExecStart=purr ' "ExecStart=$out/bin/purr " \
          --replace-fail 'ExecReload=/bin/kill ' 'ExecReload=${coreutils}/bin/kill '
      done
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
