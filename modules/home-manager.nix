nfuPackages:
{
  config,
  lib,
  ...
}:
let
  cfg = config.programs.nfu;
in
{
  imports = [ (import ./common.nix nfuPackages) ];

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];
  };
}
