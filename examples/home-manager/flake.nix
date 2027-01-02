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
      self,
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
            target = "user@host";
          })
        ];
      };
    in
    {
      homeConfigurations."user@host" = home-manager.lib.homeManagerConfiguration {
        inherit pkgs;
        modules = [
          nfu.homeManagerModules.default
          (
            # Take packages from this `pkgs`: automatic discovery leaves out
            # what comes from the one in the `let` above.
            { pkgs, ... }:
            {
              home.username = "user";
              home.homeDirectory = "/home/user";
              home.stateVersion = "25.05";
              home.packages = [ pkgs.ripgrep ];

              programs.nfu = {
                enable = true;
                packages = {
                  mode = "auto";
                };
              };
            }
          )
        ];
      };

      # The targets of nfu: one per host and home of this flake.
      nfu.targets = nfu.lib.hosts self;
    };
}
