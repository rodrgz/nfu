nfuPackages:
{
  config,
  lib,
  ...
}@args:
let
  cfg = config.programs.nfu;
  overlaysLib = import ../lib/overlays.nix;
  flakeInputs = args.inputs or { };
in
{
  imports = [ (import ./common.nix nfuPackages) ];

  options.programs.nfu.applyOverlay = lib.mkOption {
    type = lib.types.bool;
    default = false;
    description = ''
      Automatically register nfu.lib.mkOverlay in nixpkgs.overlays.
      Requires lockFile to be set and flake inputs to be available via specialArgs.
      Leave false when composing nfu.lib.mkOverlay in flake.nix overlays.
    '';
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        environment.systemPackages = [ cfg.package ];
      }
      (lib.mkIf cfg.applyOverlay {
        assertions = [
          {
            assertion = cfg.lockFile != null;
            message = "programs.nfu.applyOverlay requires programs.nfu.lockFile to be set.";
          }
          {
            assertion = flakeInputs != { };
            message = "programs.nfu.applyOverlay requires flake inputs via specialArgs (or compose nfu.lib.mkOverlay in flake.nix).";
          }
        ];

        nixpkgs.overlays = [
          (overlaysLib.mkOverlay {
            inputs = flakeInputs;
            lockFile = cfg.lockFile;
            target = cfg.target;
          })
        ];
      })
    ]
  );
}
