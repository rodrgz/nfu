nfuPackages:
{
  config,
  lib,
  options,
  ...
}@args:
let
  cfg = config.programs.nfu;
  opts = options.programs.nfu;
  # Home Manager passes it when it runs inside NixOS or nix-darwin.
  osConfig = args.osConfig or null;
  policyOptions = [
    opts.buildCommand
  ]
  ++ lib.concatMap lib.attrValues [
    opts.inputs
    opts.fallback
    opts.packages
  ];
  # Option defaults have priority 1500.
  setsPolicy = lib.any (option: option.highestPrio < 1500) policyOptions;
in
{
  imports = [ (import ./common.nix nfuPackages) ];

  config = lib.mkMerge [
    (lib.mkIf cfg.enable {
      home.packages = [ cfg.package ];
    })
    {
      warnings = lib.optional (osConfig != null && setsPolicy) ''
        programs.nfu has policy settings in Home Manager, which nfu never reads
        when Home Manager runs inside NixOS or nix-darwin. Set the policy in the
        system configuration instead, as programs.nfu of NixOS or nix-darwin.
      '';
    }
  ];
}
