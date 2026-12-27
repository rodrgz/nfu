{
  description = "NixOS configuration integrated with nfu";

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
    {
      nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        specialArgs = { inherit inputs; };
        modules = [
          nfu.nixosModules.default
          {
            nixpkgs.overlays = [
              (nfu.lib.mkOverlay {
                inherit inputs;
                lockFile = ./nfu.lock;
              })
            ];

            programs.nfu = {
              enable = true;
              lockFile = ./nfu.lock;
              inputs = {
                primary = "nixpkgs";
                secondary = "nixpkgs-stable";
              };
              fallback = {
                enable = true;
                order = [
                  "primary"
                  "last_known_good"
                  "secondary"
                ];
              };
              packages = {
                mode = "explicit";
                include = [
                  "qutebrowser"
                  "firefox"
                ];
              };
            };
          }
        ];
      };
    };
}
