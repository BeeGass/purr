{
  description = "purr: fast, formally verified workload manager with Slurm commands";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  # The last Nixpkgs release with Intel Mac tooling, used only to package that client.
  inputs.intelMacPkgs.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";

  outputs = { self, nixpkgs, intelMacPkgs }:
    let
      current = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      intelMac = "x86_64-darwin";
      forAllSystems = nixpkgs.lib.genAttrs (current ++ [ intelMac ]);
    in
    {
      packages = forAllSystems (system:
        let
          source = if system == intelMac then intelMacPkgs else nixpkgs;
          pkgs = import source { inherit system; };
          purr = pkgs.callPackage ./package.nix { };
        in
        {
          inherit purr;
          default = purr;
        });

      apps = forAllSystems (system: {
        default = {
          type = "app";
          inherit (self.packages.${system}.default) meta;
          program = "${self.packages.${system}.default}/bin/purr";
        };
      });
    };
}
