{
  description = "Standalone Home Manager configuration integrated with nfu";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nixpkgs-stable.url = "github:NixOS/nixpkgs/nixos-26.11";
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    nfu = {
      url = "github:rodrgz/nfu";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      home-manager,
      nfu,
      ...
    }@inputs:
    let
      pkgs = import nixpkgs {
        system = "x86_64-linux";
        overlays = [
          (nfu.lib.mkOverlay {
            inherit inputs;
            lockFile = ./nfu.lock;
          })
        ];
      };
    in
    {
      homeConfigurations."user@host" = home-manager.lib.homeManagerConfiguration {
        inherit pkgs;
        modules = [
          nfu.homeManagerModules.default
          {
            home.username = "user";
            home.homeDirectory = "/home/user";
            home.stateVersion = "25.05";

            programs.nfu = {
              enable = true;
              lockFile = ./nfu.lock;
              packages = {
                mode = "auto";
              };
            };
          }
        ];
      };
    };
}
