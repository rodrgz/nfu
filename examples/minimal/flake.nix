{
  description = "Minimal Nix flake using nfu without NixOS or Home Manager modules";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nixpkgs-stable.url = "github:NixOS/nixpkgs/nixos-26.11";
    nfu = {
      url = "github:rodrgz/nfu";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      nfu,
      ...
    }@inputs:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [
          (nfu.lib.mkOverlay {
            inherit inputs;
            lockFile = ./nfu.lock;
            target = "default";
          })
        ];
      };
    in
    {
      packages.${system} = {
        default = pkgs.hello;
        inherit (pkgs) hello;
      };

      # What nfu reads: the targets and, for a target without the nfu module,
      # its policy.
      nfu.targets.default = {
        attr = "packages.x86_64-linux.default";
        pkgsAttr = "packages.x86_64-linux";
        checks = false;
        inputs = {
          primary = "nixpkgs";
          secondary = "nixpkgs-stable";
        };
        # Without a "cache:" step, so that the tutorial falls back to local
        # history.
        fallback.order = [
          "primary"
          "last_known_good"
          "secondary"
        ];
        packages = {
          mode = "explicit";
          include = [ "hello" ];
        };
      };
    };
}
