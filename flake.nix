{
  description = "nfu (Nix Flake Updater) - transactional Nix flake updates with binary-cache awareness and per-package fallbacks";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    {
      self,
      nixpkgs,
    }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems =
        f: nixpkgs.lib.genAttrs supportedSystems (system: f nixpkgs.legacyPackages.${system});
      nfuLib = import ./lib;
      packagesBySystem = forAllSystems (
        pkgs:
        let
          nfu = pkgs.callPackage ./nix/package.nix { };
        in
        {
          inherit nfu;
          default = nfu;
        }
      );
    in
    {
      lib = nfuLib;

      packages = packagesBySystem;

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${packagesBySystem.${pkgs.stdenv.hostPlatform.system}.default}/bin/nfu";
          meta.description = "Transactional Nix flake updater";
        };
        nfu = {
          type = "app";
          program = "${packagesBySystem.${pkgs.stdenv.hostPlatform.system}.nfu}/bin/nfu";
          meta.description = "Transactional Nix flake updater";
        };
      });

      overlays.default = final: _prev: {
        nfu = packagesBySystem.${final.stdenv.hostPlatform.system}.nfu;
      };

      nixosModules.default = import ./modules/nixos.nix packagesBySystem;
      homeManagerModules.default = import ./modules/home-manager.nix packagesBySystem;
      darwinModules.default = import ./modules/darwin.nix packagesBySystem;

      templates.default = {
        path = ./templates/default;
        description = "Minimal Nix flake integrated with nfu (Nix Flake Updater)";
      };

      checks = forAllSystems (
        pkgs:
        import ./tests/nix {
          inherit pkgs self nixpkgs;
          nfuPackage = packagesBySystem.${pkgs.stdenv.hostPlatform.system}.default;
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            curl
            git
            nixfmt
          ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
