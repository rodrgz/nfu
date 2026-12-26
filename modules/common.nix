nfuPackages:
{
  lib,
  config,
  options,
  pkgs,
  ...
}@args:
let
  inherit (lib)
    mkEnableOption
    mkOption
    types
    ;
  cfg = config.programs.nfu;
  opts = options.programs.nfu;
  # Option defaults have priority 1500. Keep explicit definitions even
  # when their value equals the default (including null and empty lists).
  explicit = opt: opt.highestPrio < 1500;
  specified = group: lib.mapAttrs (_: opt: opt.value) (lib.filterAttrs (_: explicit) group);
  discoveryLib = import ../lib/discovery.nix;
  moduleInputs = args.inputs or { };

  packagePolicySubmodule = types.submodule {
    options = {
      allowLocalBuild = mkOption {
        type = types.nullOr types.bool;
        default = null;
        description = ''
          Whether local compilation is permitted when a binary is unavailable.
          When null, inferred automatically (true for unfree or .fhs packages, false otherwise).
        '';
      };

      checkAttr = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Optional attribute path to probe during dry-run/build checks (defaults to the package attribute).
        '';
      };
    };
  };
in
{
  options.programs.nfu = {
    enable = mkEnableOption "nfu (Nix Flake Updater) integration and declarative update policy";

    package = mkOption {
      type = types.package;
      default = nfuPackages.${pkgs.stdenv.hostPlatform.system}.default;
      description = "The nfu CLI package to install.";
    };

    lockFile = mkOption {
      type = types.nullOr (types.either types.path types.str);
      default = null;
      description = "Path to nfu.lock relative to the flake or as a Nix path.";
    };

    target = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Optional target name for target-scoped nfu.lock overrides.";
    };

    buildCommand = mkOption {
      type = types.nullOr (types.either types.str (types.listOf types.str));
      default = null;
      description = ''
        Optional Nix-compatible build command used when streaming live build output
        with -v/--verbose. Accepts either a binary name (e.g. "nom", expanded to
        "<cmd> build --no-link --no-update-lock-file {target}") or a full argv list
        with a "{target}" placeholder (e.g. [ "nix" "build" "--no-link" "--no-update-lock-file" "-L" "{target}" ]).
        Defaults to standard "nix".
      '';
    };

    inputs = {
      primary = mkOption {
        type = types.str;
        default = "nixpkgs";
        description = "Name of the primary nixpkgs flake input.";
      };

      secondary = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional name of the secondary nixpkgs flake input used for fallback.";
      };
    };

    fallback = {
      order = mkOption {
        type = types.nullOr (types.listOf types.str);
        default = null;
        description = ''
          Ordered package attempts starting with primary. Subsequent entries
          may be cache:<url>, last_known_good, secondary or build.
          Leave null to inherit the TOML order or use legacy settings.
        '';
      };

      enable = mkOption {
        type = types.bool;
        default = true;
        description = "Enable automatic per-package fallback when the primary package cannot be used.";
      };

      preferBinaryCache = mkOption {
        type = types.bool;
        default = true;
        description = "Query binary caches before allowing local builds on managed packages.";
      };

      preferSecondaryOverLastKnownGood = mkOption {
        type = types.bool;
        default = false;
        description = "Try the secondary input before the last validated primary revision when both are enabled.";
      };

      allowSecondary = mkOption {
        type = types.bool;
        default = true;
        description = "Allow falling back to the configured secondary nixpkgs input.";
      };

      allowLastKnownGood = mkOption {
        type = types.bool;
        default = true;
        description = "Allow falling back to the last validated primary nixpkgs revision for a package.";
      };

      remoteCacheCheck = mkOption {
        type = types.bool;
        default = false;
        description = "When true, also verify transitive closure availability on remote binary caches.";
      };

      remoteCaches = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = ''
          Remote binary cache URLs checked when remoteCacheCheck is true.
          When empty, nfu uses the configured Nix substituters (falling back to https://cache.nixos.org).
        '';
      };
    };

    packages = {
      mode = mkOption {
        type = types.enum [
          "explicit"
          "auto"
        ];
        default = "explicit";
        description = ''
          How managed packages are selected:
          - "explicit": manage only packages listed in programs.nfu.packages.include.
          - "auto": automatically discover independent user applications while excluding
            system libraries, drivers, desktop/WM components, core shells, and coupled toolchains.
        '';
      };

      include = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "Packages to manage (required in explicit mode; extra opt-in packages in auto mode).";
      };

      exclude = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "Additional package attribute names excluded from automatic discovery.";
      };

      policy = mkOption {
        type = types.attrsOf packagePolicySubmodule;
        default = { };
        description = "Optional per-package overrides for allowLocalBuild or checkAttr.";
      };
    };

    _internal = {
      spec = mkOption {
        type = types.attrs;
        readOnly = true;
        internal = true;
        description = "Machine-readable update policy exported for the nfu CLI.";
      };

      discover = mkOption {
        type = types.unspecified;
        readOnly = true;
        internal = true;
        description = "Pure discovery function evaluated by the nfu CLI via nix eval --apply.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    programs.nfu._internal = {
      spec = {
        version = 2;
        enable = cfg.enable;
        inputs = specified opts.inputs;
        fallback = specified opts.fallback;
        packages = specified opts.packages;
      }
      // lib.optionalAttrs (explicit opts.buildCommand) { inherit (cfg) buildCommand; };

      discover =
        target:
        let
          specialArgs = target._module.specialArgs or { };
          flakeInputs = if moduleInputs != { } then moduleInputs else (specialArgs.inputs or { });
          primaryInput =
            if builtins.hasAttr cfg.inputs.primary flakeInputs then flakeInputs.${cfg.inputs.primary} else null;
        in
        discoveryLib.discoverFromTarget {
          inherit target primaryInput;
          mode = cfg.packages.mode;
          include = cfg.packages.include;
          exclude = cfg.packages.exclude;
          policy = cfg.packages.policy;
        };
    };
  };
}
