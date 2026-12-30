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
    };
}
