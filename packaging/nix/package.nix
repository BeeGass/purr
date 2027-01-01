# Nix / NixOS package using static musl binaries on Linux (zero dynamic-linker patching required)
# and native Mach-O binaries on macOS:
#   nix profile add "github:BeeGass/purr/main?dir=packaging/nix#purr"
#   nix run "github:BeeGass/purr/main?dir=packaging/nix" -- version
{ lib, stdenvNoCC, fetchurl, installShellFiles, coreutils }:

let
  version = "0.2.2";
  sources = {
    x86_64-linux = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-linux-x86_64-musl.tar.gz";
      sha256 = "dcd0dc663bfac19e15859b516ac061da630b258d35e65ecbd662f88d1e91b563"; # PIN:purr-linux-x86_64-musl.tar.gz
    };
    aarch64-linux = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-linux-aarch64-musl.tar.gz";
      sha256 = "6414f029171b7dbf43b3fbda3ddcd5102a6b10202a87fa98db73a9fc1f78c778"; # PIN:purr-linux-aarch64-musl.tar.gz
    };
    aarch64-darwin = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-macos-arm64.tar.gz";
      sha256 = "e5122ad94c9fb53103b4ebb98d8f1c3314b47c8e6fbd76cfb5ec5b78f4022e52"; # PIN:purr-macos-arm64.tar.gz
    };
    x86_64-darwin = {
      url = "https://github.com/BeeGass/purr/releases/download/v${version}/purr-${version}-macos-x86_64.tar.gz";
      sha256 = "645e1c80f3584a5721dfbfb6412ca920ca9c614038dbafd8246ad32f5f451fe5"; # PIN:purr-macos-x86_64.tar.gz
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
