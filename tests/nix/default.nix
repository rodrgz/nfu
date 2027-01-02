{
  pkgs,
  self,
  nixpkgs,
  nfuPackage,
}:
let
  inherit (pkgs) lib;
  nfuLib = self.lib;
  lockLib = import ../../lib/lock.nix { };
  discoveryLib = import ../../lib/discovery.nix (import ../../lib/channel-pkgs.nix);
  system = pkgs.stdenv.hostPlatform.system;

  mkCheck =
    name: assertions:
    pkgs.runCommand name { } ''
      set -eu
      ${lib.concatMapStringsSep "\n" (
        { condition, message }:
        ''
          if ! ${if condition then "true" else "false"}; then
            echo ${lib.escapeShellArg message} >&2
            exit 1
          fi
        ''
      ) assertions}
      touch "$out"
    '';

  # Synthetic fake nixpkgs directories for offline pure overlay tests.
  fakeStableSrc = pkgs.writeTextDir "default.nix" ''
    { localSystem, config ? {} }:
    {
      stdenv.hostPlatform.system = localSystem.system;
      config = config;
      foo.bar = "stable";
      qutebrowser = {
        type = "derivation";
        name = "qutebrowser-stable";
        version = "3.7.0-stable";
        allowUnfreeForwarded = config.allowUnfree or false;
        insecureForwarded = config.permittedInsecurePackages or [];
      };
      hello = {
        type = "derivation";
        name = "hello-stable";
      };
    }
  '';

  fakeHistoricalSrc = pkgs.writeTextDir "default.nix" ''
    { localSystem, config ? {} }:
    {
      stdenv.hostPlatform.system = localSystem.system;
      config = config;
      foo.nested.baz = "historical";
      qutebrowser = {
        type = "derivation";
        name = "qutebrowser-lkg-aaaa";
        version = "3.6.0-lkg";
      };
    }
  '';

  basePrev = {
    foo = {
      bar = "primary";
      sibling = "keep";
      nested.other = "other";
    };
    stdenv.hostPlatform.system = system;
    config = {
      allowUnfree = true;
      permittedInsecurePackages = [ "qutebrowser-3.7.0" ];
    };
    qutebrowser = {
      type = "derivation";
      name = "qutebrowser-primary";
    };
    hello = {
      type = "derivation";
      name = "hello-primary";
    };
  };

  emptyOverlay = nfuLib.mkOverlay {
    target = "host";
    inputs = { };
    lockFile = lockLib.emptyLock;
  };

  stableLock = {
    version = 1;
    targets.host.primary = "nixpkgs";
    targets.host.overrides.qutebrowser = {
      source = "input";
      input = "nixpkgs-stable";
      reason = "cache-miss";
    };
  };

  stableOverlay = nfuLib.mkOverlay {
    target = "host";
    inputs.nixpkgs-stable = fakeStableSrc;
    lockFile = stableLock;
  };
  stableApplied = stableOverlay basePrev basePrev;

  lkgLock = {
    version = 1;
    targets.host.primary = "nixpkgs";
    targets.host.overrides.qutebrowser = {
      source = "last-known-good";
      locked = {
        type = "github";
        owner = "nixos";
        repo = "nixpkgs";
        rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        narHash = "sha256-test-hash-aaaa=";
      };
      reason = "eval-failure";
    };
  };

  lkgOverlay = nfuLib.mkOverlay {
    target = "host";
    inputs = { };
    lockFile = lkgLock;
    fetchTree =
      locked:
      if locked.rev == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" then
        fakeHistoricalSrc
      else
        throw "unexpected rev";
  };
  lkgApplied = lkgOverlay basePrev basePrev;

  tarballLock = {
    version = 1;
    targets.host.primary = "nixpkgs";
    targets.host.overrides.qutebrowser = {
      source = "last-known-good";
      locked = {
        type = "tarball";
        url = "https://example.org/nixpkgs.tar.gz";
        narHash = "sha256-tarball-test=";
      };
      reason = "cache-miss";
    };
  };
  tarballApplied =
    (nfuLib.mkOverlay {
      target = "host";
      inputs = { };
      lockFile = tarballLock;
      fetchTree =
        locked:
        if locked.narHash == "sha256-tarball-test=" then
          fakeHistoricalSrc
        else
          throw "unexpected tarball narHash";
    })
      basePrev
      basePrev;

  releaseOverlay = nfuLib.mkOverlay {
    inputs = { };
    lockFile = {
      version = 1;
      targets.host.primary = "nixpkgs";
      targets.host.overrides.qutebrowser = lkgLock.targets.host.overrides.qutebrowser // {
        source = "release";
        reason = "cache-miss";
      };
    };
    target = "host";
    fetchTree =
      locked:
      assert locked == lkgLock.targets.host.overrides.qutebrowser.locked;
      fakeHistoricalSrc;
  };
  releaseApplied = releaseOverlay basePrev basePrev;

  nestedOverlay = nfuLib.mkOverlay {
    inputs.nixpkgs-stable = fakeStableSrc;
    fetchTree = _: fakeHistoricalSrc;
    lockFile = {
      version = 1;
      targets.host.primary = "nixpkgs";
      targets.host.overrides = {
        "foo.bar" = stableLock.targets.host.overrides.qutebrowser;
        "foo.nested.baz" = lkgLock.targets.host.overrides.qutebrowser;
      };
    };
    target = "host";
  };
  nestedApplied = nestedOverlay basePrev basePrev;

  multiTargetLock = {
    version = 1;
    targets.host.primary = "nixpkgs";
    targets.host.overrides.qutebrowser = {
      source = "input";
      input = "nixpkgs-stable";
      reason = "cache-miss";
    };
  };
  multiTargetHost =
    (nfuLib.mkOverlay {
      inputs.nixpkgs-stable = fakeStableSrc;
      lockFile = multiTargetLock;
      target = "host";
    })
      basePrev
      basePrev;
  multiTargetOther =
    (nfuLib.mkOverlay {
      inputs.nixpkgs-stable = fakeStableSrc;
      lockFile = multiTargetLock;
      target = "server";
    })
      basePrev
      basePrev;

  # A user setting that changes how btop is built.
  cudaConfig = {
    allowUnfree = true;
    cudaSupport = true;
  };
  cudaPkgs = import nixpkgs {
    localSystem.system = system;
    config = cudaConfig;
  };
  # The same nixpkgs as the fallback, so only the forwarded settings can differ.
  cudaFallback = import nixpkgs {
    localSystem.system = system;
    config = cudaConfig;
    overlays = [
      (nfuLib.mkOverlay {
        target = "host";
        inputs.nixpkgs-stable = nixpkgs.outPath;
        lockFile = {
          version = 1;
          targets.host.primary = "nixpkgs";
          targets.host.overrides.btop = stableLock.targets.host.overrides.qutebrowser;
        };
      })
    ];
  };

  # A nixpkgs whose one option has a default that differs between revisions.
  fakeRevision =
    default:
    pkgs.writeTextDir "default.nix" ''
      { localSystem, config ? { }, overlays ? [ ] }:
      {
        path = ./.;
        stdenv.hostPlatform.system = localSystem.system;
        config = { buildByDefault = ${lib.boolToString default}; } // config;
        hello = {
          type = "derivation";
          name = "hello";
          seenConfig = config;
        };
      }
    '';
  primaryRevision = import (fakeRevision true) {
    localSystem.system = system;
    config.userSetting = "kept";
  };
  revisionApplied =
    (nfuLib.mkOverlay {
      target = "host";
      inputs.nixpkgs-stable = fakeRevision false;
      lockFile = {
        version = 1;
        targets.host.primary = "nixpkgs";
        targets.host.overrides.hello = stableLock.targets.host.overrides.qutebrowser;
      };
    })
      primaryRevision
      primaryRevision;

  moduleLockFile = builtins.toFile "nfu-module-test.lock" (builtins.toJSON multiTargetLock);

  evalSystemModuleWith =
    module: extraConfig:
    lib.evalModules {
      specialArgs.inputs.nixpkgs-stable = fakeStableSrc;
      modules = [
        (
          { lib, ... }:
          {
            options = {
              environment.systemPackages = lib.mkOption {
                type = lib.types.listOf lib.types.package;
                default = [ ];
              };
              nixpkgs.overlays = lib.mkOption {
                type = lib.types.listOf lib.types.unspecified;
                default = [ ];
              };
              assertions = lib.mkOption {
                type = lib.types.listOf lib.types.attrs;
                default = [ ];
              };
            };
            config._module.args.pkgs = pkgs;
          }
        )
        module
        {
          programs.nfu = {
            enable = true;
            applyOverlay = true;
            lockFile = moduleLockFile;
            target = "host";
            buildCommand = [
              "nix"
              "build"
              "--no-link"
              "--no-update-lock-file"
              "-L"
              "{target}"
            ];
            inputs = {
              primary = "nixpkgs";
              secondary = "nixpkgs-stable";
            };
            packages = {
              mode = "explicit";
              include = [ "hello" ];
            };
          };
        }
        extraConfig
      ];
    };

  evalSystemModule = module: evalSystemModuleWith module { };

  evalNixosModule = evalSystemModule self.nixosModules.default;
  evalDarwinModule = evalSystemModule self.darwinModules.default;

  evalDisabledSystemModule =
    module:
    lib.evalModules {
      modules = [
        (
          { lib, ... }:
          {
            options = {
              environment.systemPackages = lib.mkOption {
                type = lib.types.listOf lib.types.package;
                default = [ ];
              };
              nixpkgs.overlays = lib.mkOption {
                type = lib.types.listOf lib.types.unspecified;
                default = [ ];
              };
              assertions = lib.mkOption {
                type = lib.types.listOf lib.types.attrs;
                default = [ ];
              };
            };
            config._module.args.pkgs = pkgs;
          }
        )
        module
        {
          programs.nfu.enable = false;
        }
      ];
    };

  evalHomeModuleWith =
    specialArgs: module:
    lib.evalModules {
      inherit specialArgs;
      modules = [
        (
          { lib, ... }:
          {
            options = {
              home.packages = lib.mkOption {
                type = lib.types.listOf lib.types.package;
                default = [ ];
              };
              warnings = lib.mkOption {
                type = lib.types.listOf lib.types.str;
                default = [ ];
              };
            };
            config._module.args.pkgs = pkgs;
          }
        )
        self.homeManagerModules.default
        module
      ];
    };

  evalDisabledHomeModule = evalHomeModuleWith { } { programs.nfu.enable = false; };

  moduleOverlayApplied = (builtins.head evalNixosModule.config.nixpkgs.overlays) basePrev basePrev;

  darwinOverlayApplied = (builtins.head evalDarwinModule.config.nixpkgs.overlays) basePrev basePrev;

  # Evaluate a minimal Home Manager module importing nfu.homeManagerModules.default.
  evalHomeModule = evalHomeModuleWith { } {
    programs.nfu = {
      enable = true;
      inputs.secondary = null;
      fallback.order = [
        "primary"
        "cache:https://cache.nixos.org"
      ];
      buildCommand = null;
      packages = {
        mode = "explicit";
        include = [ "hello" ];
        exclude = [ ];
        policy.hello = { };
      };
    };
  };

  homeWarnings =
    specialArgs: nfu: (evalHomeModuleWith specialArgs { programs.nfu = nfu; }).config.warnings;

  # One definition of each policy option, most of them equal to the default.
  homePolicySettings = [
    { buildCommand = null; }
    { inputs.primary = "nixpkgs"; }
    { inputs.secondary = null; }
    { fallback.enable = true; }
    { fallback.order = null; }
    { packages.mode = "explicit"; }
    { packages.include = [ ]; }
    { packages.exclude = [ ]; }
    { packages.policy = { }; }
  ];

  cudaDiscovered = discoveryLib.discoverFromTarget {
    target =
      (lib.evalModules {
        modules = [
          (
            { lib, pkgs, ... }:
            {
              options.home.packages = lib.mkOption {
                type = lib.types.listOf lib.types.package;
                default = [ ];
              };
              config.home.packages = [ pkgs.btop ];
            }
          )
          { _module.args.pkgs = cudaPkgs; }
        ];
      })
      // {
        pkgs = cudaPkgs;
      };
    primaryInput = nixpkgs.outPath;
  };

  explicitDiscovered = discoveryLib.discoverExplicit {
    inherit pkgs;
    include = [
      "hello"
      "hello"
    ];
  };

  # A package that does not evaluate, with a check attribute that does.
  brokenBaseDiscovered = discoveryLib.discoverExplicit {
    pkgs = {
      app = {
        type = "derivation";
        drvPath = throw "app does not evaluate";
      };
      app-unwrapped = {
        type = "derivation";
        drvPath = "/nix/store/00000000000000000000000000000000-app-unwrapped.drv";
      };
    };
    include = [ "app" ];
    policy.app.checkAttr = "app-unwrapped";
  };

  helloTarget =
    (lib.evalModules {
      modules = [
        (
          { lib, ... }:
          {
            options.home.packages = lib.mkOption {
              type = lib.types.listOf lib.types.package;
              default = [ ];
            };
            config._module.args.pkgs = pkgs;
          }
        )
      ];
    })
    // {
      inherit pkgs;
    };

  discoverHello =
    mode: policy:
    discoveryLib.discoverFromTarget {
      target = helloTarget;
      inherit mode policy;
      include = [ "hello" ];
    };

  autoHelloNullCheck = discoverHello "auto" {
    hello = {
      allowLocalBuild = true;
      checkAttr = null;
    };
  };
  explicitHelloNullCheck = discoverHello "explicit" {
    hello = {
      allowLocalBuild = true;
      checkAttr = null;
    };
  };
  autoHelloOmittedCheck = discoverHello "auto" {
    hello = {
      allowLocalBuild = true;
    };
  };
  explicitHelloOmittedCheck = discoverHello "explicit" {
    hello = {
      allowLocalBuild = true;
    };
  };
  autoHelloExplicitCheck = discoverHello "auto" {
    hello = {
      checkAttr = "hello";
    };
  };
  explicitHelloExplicitCheck = discoverHello "explicit" {
    hello = {
      checkAttr = "hello";
    };
  };

  syntheticFhsPkgs =
    let
      base = {
        path = "/synthetic/nixpkgs";
        fhsApp = {
          type = "derivation";
          drvPath = "/nix/store/00000000000000000000000000000000-fhsapp.drv";
          version = "1.0.0";
          meta = {
            mainProgram = "fhsapp";
            position = "/synthetic/nixpkgs/pkgs/by-name/fh/fhsapp/package.nix:1";
            unfree = false;
          };
          fhs = {
            type = "derivation";
            drvPath = "/nix/store/11111111111111111111111111111111-fhsapp-fhs.drv";
            version = "1.0.0";
            meta = {
              mainProgram = "fhsapp";
              position = "/synthetic/nixpkgs/pkgs/by-name/fh/fhsapp/package.nix:2";
              unfree = false;
            };
          };
        };
        other = {
          type = "derivation";
          drvPath = "/nix/store/22222222222222222222222222222222-other.drv";
          version = "1.0.0";
          meta = {
            mainProgram = "other";
            position = "/synthetic/nixpkgs/pkgs/by-name/ot/other/package.nix:1";
            unfree = false;
          };
        };
        brokenApp = {
          type = "derivation";
          drvPath = throw "broken";
          version = "1.0.0";
          meta = {
            mainProgram = "broken";
            position = "/synthetic/nixpkgs/pkgs/by-name/br/broken/package.nix:1";
            unfree = false;
          };
        };
        extend = overlay: base // (overlay base base);
      };
    in
    base;

  syntheticFhsTarget =
    (lib.evalModules {
      modules = [
        (
          { lib, pkgs, ... }:
          {
            options.home.packages = lib.mkOption {
              type = lib.types.listOf lib.types.unspecified;
              default = [ ];
            };
            config = {
              _module.args.pkgs = syntheticFhsPkgs;
              home.packages = [ pkgs.fhsApp.fhs ];
            };
          }
        )
      ];
    })
    // {
      pkgs = syntheticFhsPkgs;
    };

  autoFhsNullPolicy = discoveryLib.discoverFromTarget {
    target = syntheticFhsTarget;
    mode = "auto";
    policy.fhsApp = {
      checkAttr = null;
    };
  };
  autoFhsOverridePolicy = discoveryLib.discoverFromTarget {
    target = syntheticFhsTarget;
    mode = "auto";
    policy.fhsApp = {
      checkAttr = "fhsApp";
    };
  };
  autoFhsManualCheckPolicy = discoveryLib.discoverFromTarget {
    target = syntheticFhsTarget;
    mode = "auto";
    policy.fhsApp = {
      checkAttr = "other";
    };
  };
  syntheticBrokenReport = discoveryLib.discoverFromTargetReport {
    target =
      (lib.evalModules {
        modules = [
          (
            { pkgs, ... }:
            {
              options.home.packages = lib.mkOption {
                type = lib.types.listOf lib.types.unspecified;
                default = [ ];
              };
              config = {
                _module.args.pkgs = syntheticFhsPkgs;
                home.packages = [
                  pkgs.other
                  pkgs.brokenApp
                ];
              };
            }
          )
        ];
      })
      // {
        pkgs = syntheticFhsPkgs;
      };
    mode = "auto";
  };
  syntheticHealthyReport = discoveryLib.discoverFromTargetReport {
    target = syntheticFhsTarget;
    mode = "auto";
  };
  syntheticReport =
    config:
    discoveryLib.discoverFromTargetReport {
      target = {
        inherit config;
        pkgs = syntheticFhsPkgs;
      };
    };
  taggedOther = syntheticFhsPkgs.other // {
    __nfuAttr = "other";
    __nfuCheckAttr = "other";
  };
  # Discovery over a Home Manager shaped configuration, with the module system
  # evaluating options that were removed.
  moduleReport =
    modules:
    discoveryLib.discoverFromTargetReport {
      target =
        (lib.evalModules {
          modules = [
            {
              options.home.packages = lib.mkOption {
                type = lib.types.listOf lib.types.unspecified;
                default = [ ];
              };
              options.assertions = lib.mkOption {
                type = lib.types.listOf lib.types.unspecified;
                default = [ ];
              };
            }
          ]
          ++ modules;
        })
        // {
          pkgs = syntheticFhsPkgs;
        };
      mode = "auto";
    };
  removedProgramsReport = moduleReport [
    (lib.mkRemovedOptionModule [ "programs" "whole" ] "It is gone.")
    (lib.mkRemovedOptionModule [ "programs" "partial" "enable" ] "It is gone.")
  ];
  unreadableActiveReport = moduleReport [
    (
      { config, ... }:
      {
        options.programs.active.enable = lib.mkOption {
          type = lib.types.bool;
          default = true;
          apply = _: throw "enable unavailable";
        };
        config.home.packages = lib.mkIf config.programs.active.enable [ taggedOther ];
      }
    )
  ];
  goldenValidDir = ../fixtures/lock-v1/valid;
  goldenInvalidDir = ../fixtures/lock-v1/invalid;
  goldenValidFiles = builtins.sort builtins.lessThan (
    builtins.attrNames (builtins.readDir goldenValidDir)
  );
  goldenInvalidFiles = builtins.sort builtins.lessThan (
    builtins.attrNames (builtins.readDir goldenInvalidDir)
  );
in
{
  nfu-lock-golden-fixtures = mkCheck "nfu-lock-golden-fixtures" (
    [
      {
        condition = goldenValidFiles != [ ] && goldenInvalidFiles != [ ];
        message = "golden lock-v1 fixture directories must not be empty";
      }
    ]
    ++ map (name: {
      condition = (builtins.tryEval (nfuLib.readLock (goldenValidDir + "/${name}"))).success;
      message = "valid golden fixture tests/fixtures/lock-v1/valid/${name} must pass nfuLib.readLock";
    }) goldenValidFiles
    ++ map (name: {
      condition = !(builtins.tryEval (nfuLib.readLock (goldenInvalidDir + "/${name}"))).success;
      message = "invalid golden fixture tests/fixtures/lock-v1/invalid/${name} must fail nfuLib.readLock";
    }) goldenInvalidFiles
  );

  nfu-lib-hosts =
    let
      broken = throw "nfu.lib.hosts must not evaluate a host";
      attrsOf = section: names: nfuLib.hosts { ${section} = pkgs.lib.genAttrs names (_name: broken); };
      allSections = {
        nixosConfigurations.laptop = broken;
        darwinConfigurations.mac = broken;
        homeConfigurations."user@laptop" = broken;
        # Everything else in a flake is ignored.
        packages = broken;
        outPath = broken;
      };
      expected = {
        laptop.attr = "nixosConfigurations.laptop";
        mac.attr = "darwinConfigurations.mac";
        "user@laptop".attr = ''homeConfigurations."user@laptop"'';
      };
      fails = self: !(builtins.tryEval (builtins.attrNames (nfuLib.hosts self))).success;
    in
    mkCheck "nfu-lib-hosts" [
      {
        condition = nfuLib.hosts allSections == expected;
        message = "hosts must list every host of the three sections, even if none evaluates";
      }
      {
        condition = builtins.fromJSON (builtins.toJSON (nfuLib.hosts allSections)) == expected;
        message = "the result of hosts must be plain data that serializes to JSON";
      }
      {
        condition =
          nfuLib.hosts { inherit (allSections) nixosConfigurations; } == { inherit (expected) laptop; };
        message = "a missing section must count as empty";
      }
      {
        condition =
          nfuLib.hosts { } == { }
          &&
            nfuLib.hosts {
              packages = broken;
              nixosModules = broken;
            } == { };
        message = "an argument without any configuration section must give no hosts";
      }
      {
        condition =
          attrsOf "nixosConfigurations" [
            "_private"
            "Web-1"
            "user@host"
            "host.example"
            "1box"
            "-dash"
            "my host"
            "café"
            ''say"what''
          ] == {
            _private.attr = "nixosConfigurations._private";
            Web-1.attr = "nixosConfigurations.Web-1";
            "user@host".attr = ''nixosConfigurations."user@host"'';
            "host.example".attr = ''nixosConfigurations."host.example"'';
            "1box".attr = ''nixosConfigurations."1box"'';
            "-dash".attr = ''nixosConfigurations."-dash"'';
            "my host".attr = ''nixosConfigurations."my host"'';
            "café".attr = "nixosConfigurations.\"café\"";
            "say\"what".attr = ''nixosConfigurations."say\"what"'';
          };
        message = "hosts must quote names as `nfu init` does";
      }
      {
        condition =
          fails {
            nixosConfigurations.laptop = broken;
            homeConfigurations.laptop = broken;
          }
          && fails {
            darwinConfigurations.mac = broken;
            homeConfigurations.mac = broken;
          }
          && fails {
            nixosConfigurations.box = broken;
            darwinConfigurations.box = broken;
          };
        message = "a name in two sections must be an error";
      }
    ];

  nfu-lib-lock = mkCheck "nfu-lib-lock" [
    {
      condition = (nfuLib.readLock lockLib.emptyLock).version == 1;
      message = "emptyLock must parse as version 1";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.readLock {
            version = 2;
            targets = { };
          }
        )).success;
      message = "unsupported nfu.lock version must fail evaluation";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.readLock {
            version = 1;
            targets.host.primary = "nixpkgs";
            targets.host.overrides.foo = {
              source = "last-known-good";
              reason = "cache-miss";
              locked = {
                type = "github";
                owner = "nixos";
                repo = "nixpkgs";
                rev = "abc";
              };
            };
          }
        )).success;
      message = "last-known-good override without narHash must fail pure evaluation validation";
    }
    {
      condition =
        !(builtins.tryEval (
          lockLib.sanitizeLocked "foo" {
            type = "github";
            owner = "NixOS";
            repo = "nixpkgs";
            narHash = "sha256-test=";
          }
        )).success;
      message = "a locked GitHub source must include its revision";
    }
    {
      condition =
        !(builtins.tryEval (
          lockLib.sanitizeLocked "foo" {
            type = "tarball";
            narHash = "sha256-test=";
          }
        )).success;
      message = "a locked tarball source must include its URL";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.readLock {
            version = 1;
            targets.host.primary = "nixpkgs";
            targets.host.overrides.foo = {
              source = "invalid-source";
              reason = "cache-miss";
            };
          }
        )).success;
      message = "unsupported override source must fail validation";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.readLock {
            version = 1.0;
            targets = { };
          }
        )).success;
      message = "float version 1.0 must fail readLock on parsed attrsets";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.readLock {
            version = 1;
            extra = null;
          }
        )).success;
      message = "unknown root null field must fail readLock";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.readLock {
            version = 1;
            targets.inactive = {
              overrides = { };
              extra = "nope";
            };
          }
        )).success;
      message = "unknown inactive target field must fail readLock";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.readLock {
            version = 1;
            targets.host.primary = "nixpkgs";
            targets.host.overrides.hello = {
              source = "input";
              reason = "cache-miss";
              input = "nixpkgs-stable";
              extra = 1;
            };
          }
        )).success;
      message = "unknown override field must fail readLock";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.readLock {
            version = 1;
            targets.host.primary = "nixpkgs";
            targets.host.overrides.hello = {
              source = "release";
              reason = "cache-miss";
              locked = {
                type = "github";
                owner = "NixOS";
                repo = "nixpkgs";
                rev = "abc";
                narHash = "sha256-test=";
                lastModified = 1700000000;
              };
            };
          }
        )).success;
      message = "unknown field in locked source must fail readLock";
    }
  ];

  nfu-lib-overlay = mkCheck "nfu-lib-overlay" [
    {
      # `false` means that the argument has no default.
      condition = !(builtins.functionArgs nfuLib.mkOverlay).target;
      message = "mkOverlay must require target";
    }
    {
      condition =
        nestedApplied.foo.bar == "stable"
        && nestedApplied.foo.nested.baz == "historical"
        && nestedApplied.foo.sibling == "keep"
        && nestedApplied.foo.nested.other == "other"
        && !(builtins.hasAttr "foo.bar" nestedApplied);
      message = "nested package paths must preserve siblings";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.mkOverlay {
            target = "host";
            inputs = { };
            lockFile = stableLock // {
              targets.host.primary = "nixpkgs";
              targets.host.overrides = {
                foo = stableLock.targets.host.overrides.qutebrowser;
                "foo.bar" = stableLock.targets.host.overrides.qutebrowser;
              };
            };
          }
        )).success;
      message = "overlapping package paths must be rejected";
    }
    {
      condition = emptyOverlay basePrev basePrev == { };
      message = "empty nfu.lock overlay must return empty attrset without evaluating inputs";
    }
    {
      condition =
        stableApplied.qutebrowser.name == "qutebrowser-stable"
        && stableApplied.qutebrowser.passthru.nfuInput == "nixpkgs-stable"
        && stableApplied.qutebrowser.allowUnfreeForwarded == true
        && stableApplied.qutebrowser.insecureForwarded == [ "qutebrowser-3.7.0" ]
        && !(builtins.hasAttr "hello" stableApplied);
      message = "input override must substitute only the overridden package, tag nfuInput, and forward nixpkgs config";
    }
    {
      condition =
        cudaFallback.btop.passthru.nfuInput == "nixpkgs-stable"
        && cudaFallback.btop.drvPath == cudaPkgs.btop.drvPath;
      message = "a fallback must be built with the user's nixpkgs settings";
    }
    {
      condition = revisionApplied.hello.seenConfig == { userSetting = "kept"; };
      message = "a fallback must receive the user's settings but not the primary's defaults";
    }
    {
      condition =
        releaseApplied.qutebrowser.name == "qutebrowser-lkg-aaaa"
        &&
          releaseApplied.qutebrowser.passthru.nfuRevision
          == lkgLock.targets.host.overrides.qutebrowser.locked.rev
        &&
          releaseApplied.qutebrowser.passthru.nfuNarHash
          == lkgLock.targets.host.overrides.qutebrowser.locked.narHash;
      message = "release override must resolve via locked source with no flake inputs or local history";
    }
    {
      condition =
        lkgApplied.qutebrowser.name == "qutebrowser-lkg-aaaa"
        && tarballApplied.qutebrowser.passthru.nfuNarHash == "sha256-tarball-test="
        && !(tarballApplied.qutebrowser.passthru ? nfuRevision);
      message = "last-known-good override must resolve package via fetchTree locked revision or tarball narHash";
    }
    {
      condition = multiTargetHost.qutebrowser.name == "qutebrowser-stable" && multiTargetOther == { };
      message = "target-scoped overrides must apply only to the matching target";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.mkOverlay {
            target = "host";
            inputs.nixpkgs-stable = fakeStableSrc;
            lockFile = stableLock;
            exclude = [ "qutebrowser" ];
          }
        )).success;
      message = "mkOverlay must reject overrides targeting excluded packages";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.mkOverlay {
            target = "host";
            inputs.nixpkgs-stable = fakeStableSrc;
            lockFile = {
              version = 1;
              targets.host.primary = "nixpkgs";
              targets.host.overrides."foo.bar" = stableLock.targets.host.overrides.qutebrowser;
            };
            exclude = [ "foo" ];
          }
        )).success;
      message = "mkOverlay must reject nested overrides under an excluded parent path";
    }
    {
      condition =
        !(builtins.tryEval (
          (
            (nfuLib.mkOverlay {
              target = "host";
              inputs.nixpkgs-stable = fakeStableSrc;
              lockFile = {
                version = 1;
                targets.host.primary = "nixpkgs";
                targets.host.overrides."foo.bar" = stableLock.targets.host.overrides.qutebrowser;
              };
            })
              (basePrev // { foo = "not-a-set"; })
              (basePrev // { foo = "not-a-set"; })
          ).foo
        )).success;
      message = "mkOverlay must fail cleanly when nested override parent is not an attribute set";
    }
    {
      condition =
        !(builtins.tryEval (
          nfuLib.mkOverlay {
            inputs = { };
            target = "host";
            lockFile = {
              version = 1;
              targets = {
                host.overrides = { };
                inactive.extra = null;
              };
            };
          }
        )).success;
      message = "mkOverlay must reject unknown fields even in inactive targets";
    }
  ];

  nfu-modules-and-discovery = mkCheck "nfu-modules-and-discovery" [
    {
      condition =
        evalNixosModule.config.programs.nfu._internal.spec == {
          version = 1;
          target = "host";
          buildCommand = [
            "nix"
            "build"
            "--no-link"
            "--no-update-lock-file"
            "-L"
            "{target}"
          ];
          inputs = {
            primary = "nixpkgs";
            secondary = "nixpkgs-stable";
          };
          fallback = {
            enable = true;
            order = null;
          };
          packages = {
            mode = "explicit";
            include = [ "hello" ];
            exclude = [ ];
            policy = { };
          };
        }
        && !(evalNixosModule.config.programs.nfu._internal ? discover)
        && evalNixosModule.config.programs.nfu.target == "host"
        && evalNixosModule.config.programs.nfu.applyOverlay == true
        && moduleOverlayApplied.qutebrowser.name == "qutebrowser-stable"
        && builtins.elem nfuPackage evalNixosModule.config.environment.systemPackages;
      message = "nixosModules.default must export the whole policy in _internal.spec and install nfu";
    }
    {
      condition =
        darwinOverlayApplied.qutebrowser.name == "qutebrowser-stable"
        &&
          evalDarwinModule.config.programs.nfu._internal.spec
          == evalNixosModule.config.programs.nfu._internal.spec
        && builtins.elem nfuPackage evalDarwinModule.config.environment.systemPackages;
      message = "darwinModules.default must apply the selected target overlay and install nfu";
    }
    {
      condition =
        lib.all
          (
            module:
            (evalSystemModuleWith module { programs.nfu.applyOverlay = lib.mkForce false; })
            .config.programs.nfu._internal.spec.target == null
          )
          [
            self.nixosModules.default
            self.darwinModules.default
          ];
      message = "without applyOverlay, _internal.spec must not name a target";
    }
    {
      condition =
        (builtins.tryEval (
          builtins.deepSeq
            (evalSystemModuleWith self.nixosModules.default { }).config.programs.nfu._internal.spec
            true
        )).success
        &&
          lib.all
            (
              cfg:
              !(builtins.tryEval (
                builtins.deepSeq
                  (evalSystemModuleWith self.nixosModules.default {
                    programs.nfu.fallback = cfg;
                  }).config.programs.nfu._internal.spec
                  true
              )).success
            )
            [
              { preferBinaryCache = false; }
              { preferSecondaryOverLastKnownGood = true; }
              { allowSecondary = false; }
              { allowLastKnownGood = false; }
              { remoteCacheCheck = true; }
              { remoteCaches = [ "https://cache.nixos.org" ]; }
            ];
      message = "removed legacy fallback module options must fail module evaluation";
    }
    {
      condition =
        builtins.any
          (
            entry:
            !entry.assertion
            && entry.message == "programs.nfu.applyOverlay requires programs.nfu.target to be set."
          )
          (evalSystemModuleWith self.nixosModules.default { programs.nfu.target = lib.mkForce null; })
          .config.assertions;
      message = "applyOverlay without a target must fail an assertion that names the option";
    }
    {
      condition =
        evalHomeModule.config.programs.nfu._internal.spec == {
          version = 1;
          target = null;
          buildCommand = null;
          inputs = {
            primary = "nixpkgs";
            secondary = null;
          };
          fallback = {
            enable = true;
            order = [
              "primary"
              "cache:https://cache.nixos.org"
            ];
          };
          packages = {
            mode = "explicit";
            include = [ "hello" ];
            exclude = [ ];
            policy.hello = {
              allowLocalBuild = null;
              checkAttr = null;
            };
          };
        }
        && !(evalHomeModule.config.programs.nfu._internal ? discover)
        && builtins.elem nfuPackage evalHomeModule.config.home.packages;
      message = "homeManagerModules.default must export the whole policy in _internal.spec and install nfu";
    }
    {
      condition = lib.all (
        setting:
        builtins.length (homeWarnings { osConfig = { }; } ({ enable = true; } // setting)) == 1
        && builtins.length (homeWarnings { osConfig = { }; } setting) == 1
      ) homePolicySettings;
      message = "Home Manager inside a system must warn about every policy option set there";
    }
    {
      condition =
        homeWarnings { osConfig = { }; } { enable = true; } == [ ]
        &&
          lib.all
            (
              specialArgs:
              lib.all (
                setting: homeWarnings specialArgs ({ enable = true; } // setting) == [ ]
              ) homePolicySettings
            )
            [
              { }
              { osConfig = null; }
            ];
      message = "Home Manager must not warn without policy settings or outside a system";
    }
    {
      condition =
        !(evalHomeModule.options.programs.nfu ? lockFile)
        && !(evalHomeModule.options.programs.nfu ? target);
      message = "homeManagerModules.default must not offer options that it would ignore";
    }
    {
      condition =
        builtins.attrNames nfuLib == [
          "hosts"
          "mkOverlay"
          "readLock"
        ];
      message = "nfu.lib must export only hosts, mkOverlay and readLock";
    }
    {
      condition =
        (evalDisabledSystemModule self.nixosModules.default).config.programs.nfu._internal.spec == null
        && (evalDisabledSystemModule self.darwinModules.default).config.programs.nfu._internal.spec == null
        && evalDisabledHomeModule.config.programs.nfu._internal.spec == null;
      message = "importing nfu modules with programs.nfu.enable = false must leave _internal.spec as null";
    }
    {
      condition =
        builtins.length explicitDiscovered == 1
        && (builtins.head explicitDiscovered).attr == "hello"
        && (builtins.head explicitDiscovered).evalOk == true
        && (builtins.head explicitDiscovered).allowLocalBuild == false;
      message = "discoverExplicit must resolve hello with evalOk=true and allowLocalBuild=false";
    }
    {
      condition = (builtins.head brokenBaseDiscovered).evalOk == false;
      message = "evalOk must be false when the package fails to evaluate, whatever its check attribute does";
    }
    {
      condition = map (package: package.attr) cudaDiscovered == [ "btop" ];
      message = "auto discovery must list a package that the user's nixpkgs settings change";
    }
    {
      condition =
        builtins.length autoHelloNullCheck == 1
        && (builtins.head autoHelloNullCheck).evalOk == true
        && (builtins.head autoHelloNullCheck).checkAttr == "hello"
        && (builtins.head autoHelloNullCheck).allowLocalBuild == true
        && builtins.length explicitHelloNullCheck == 1
        && (builtins.head explicitHelloNullCheck).evalOk == true
        && (builtins.head explicitHelloNullCheck).checkAttr == "hello"
        && (builtins.head explicitHelloNullCheck).allowLocalBuild == true;
      message = "discoverFromTarget must fall back to attr when policy.checkAttr is null in both auto and explicit modes";
    }
    {
      condition =
        builtins.length autoHelloOmittedCheck == 1
        && (builtins.head autoHelloOmittedCheck).evalOk == true
        && (builtins.head autoHelloOmittedCheck).checkAttr == "hello"
        && (builtins.head autoHelloOmittedCheck).allowLocalBuild == true
        && builtins.length explicitHelloOmittedCheck == 1
        && (builtins.head explicitHelloOmittedCheck).evalOk == true
        && (builtins.head explicitHelloOmittedCheck).checkAttr == "hello"
        && (builtins.head explicitHelloOmittedCheck).allowLocalBuild == true;
      message = "discoverFromTarget must fall back to attr when policy omits checkAttr in both auto and explicit modes";
    }
    {
      condition =
        builtins.length autoHelloExplicitCheck == 1
        && (builtins.head autoHelloExplicitCheck).evalOk == true
        && (builtins.head autoHelloExplicitCheck).checkAttr == "hello"
        && builtins.length explicitHelloExplicitCheck == 1
        && (builtins.head explicitHelloExplicitCheck).evalOk == true
        && (builtins.head explicitHelloExplicitCheck).checkAttr == "hello";
      message = "discoverFromTarget must honor explicit policy.checkAttr in both auto and explicit modes";
    }
    {
      condition =
        builtins.length autoFhsNullPolicy == 1
        && (builtins.head autoFhsNullPolicy).attr == "fhsApp"
        && (builtins.head autoFhsNullPolicy).evalOk == true
        && (builtins.head autoFhsNullPolicy).checkAttr == "fhsApp.fhs"
        && (builtins.head autoFhsNullPolicy).allowLocalBuild == true
        && (builtins.head autoFhsNullPolicy).drvPath == syntheticFhsPkgs.fhsApp.fhs.drvPath;
      message = "discoverFromTarget auto mode must keep discovered .fhs checkAttr when policy.checkAttr is null";
    }
    {
      condition =
        builtins.length autoFhsOverridePolicy == 1
        && (builtins.head autoFhsOverridePolicy).attr == "fhsApp"
        && (builtins.head autoFhsOverridePolicy).evalOk == true
        && (builtins.head autoFhsOverridePolicy).checkAttr == "fhsApp"
        && (builtins.head autoFhsOverridePolicy).allowLocalBuild == false
        && (builtins.head autoFhsOverridePolicy).drvPath == syntheticFhsPkgs.fhsApp.drvPath;
      message = "discoverFromTarget auto mode must allow policy.checkAttr to override discovered .fhs checkAttr";
    }
    {
      condition =
        builtins.length autoFhsManualCheckPolicy == 1
        && (builtins.head autoFhsManualCheckPolicy).checkAttr == "other"
        && (builtins.head autoFhsManualCheckPolicy).allowLocalBuild == false;
      message = "discoverFromTarget must keep allowLocalBuild=false when policy.checkAttr manually overrides checkAttr";
    }
    {
      condition =
        syntheticBrokenReport.incomplete == true
        &&
          syntheticBrokenReport.unresolved == [
            {
              attr = "brokenApp";
              checkAttr = "brokenApp";
              stage = "drvPath";
            }
          ]
        && builtins.length syntheticBrokenReport.packages == 1
        && (builtins.head syntheticBrokenReport.packages).attr == "other"
        && syntheticHealthyReport.incomplete == false
        && builtins.length syntheticHealthyReport.packages == 1
        && (builtins.head syntheticHealthyReport.packages).attr == "fhsApp";
      message = "discoverFromTargetReport must identify the failing package and retain its healthy sibling";
    }
    {
      condition =
        syntheticReport {
          home.packages = [ ];
          programs.disabled = {
            enable = false;
            package = throw "disabled package must stay lazy";
          };
        } == {
          packages = [ ];
          unresolved = [ ];
          incomplete = false;
        };
      message = "empty discovery and disabled programs must be classified as complete";
    }
    {
      condition =
        (syntheticReport {
          home.packages = [ (throw "no package identity") ];
          home-manager.users = {
            broken = throw "broken user";
            healthy.home.packages = [ taggedOther ];
          };
        }).unresolved == [
          {
            attr = null;
            checkAttr = null;
            stage = "home-manager.users.broken";
          }
          {
            attr = null;
            checkAttr = null;
            stage = "__nfuAttr";
          }
        ];
      message = "broken users and unevaluated packages must be reported without a package name";
    }
    {
      condition =
        (syntheticReport {
          home.packages = [ ];
          programs.example = {
            enable = throw "enable unavailable";
            package = taggedOther;
          };
        }).unresolved == [
          {
            attr = "other";
            checkAttr = "other";
            stage = "programs.example.enable";
          }
        ];
      message = "a program enable error must preserve the tagged package identity";
    }
    {
      condition =
        removedProgramsReport == {
          packages = [ ];
          unresolved = [ ];
          incomplete = false;
        };
      message = "programs removed with mkRemovedOptionModule must not leave discovery incomplete";
    }
    {
      condition =
        map (issue: issue.stage) unreadableActiveReport.unresolved == [
          "home.packages"
          "programs.active.enable"
        ];
      message = "an active program whose enable throws must stay unresolved";
    }
    {
      condition =
        map (issue: issue.stage)
          (syntheticReport {
            home.packages = [ ];
            programs.notSet = 1;
            programs.notBoolean.enable = "yes";
            programs.brokenPackage = {
              enable = true;
              package = throw "package unavailable";
            };
          }).unresolved == [
          "programs.brokenPackage.package"
          "programs.notBoolean.enable"
          "programs.notSet"
        ];
      message = "a readable configuration must still report a program it cannot classify";
    }
  ];

  nfu-rustfmt = pkgs.runCommand "nfu-rustfmt" { nativeBuildInputs = [ pkgs.rustfmt ]; } ''
    set -eu
    cd "${nfuPackage.src}"
    find src tests -name '*.rs' -print0 | xargs -0 rustfmt --edition 2024 --check
    touch "$out"
  '';

  nfu-clippy = pkgs.rustPlatform.buildRustPackage {
    name = "nfu-clippy";
    inherit (nfuPackage) src cargoDeps;
    nativeBuildInputs = [ pkgs.clippy ];
    buildPhase = "cargo clippy --frozen --all-targets -- -D warnings";
    doCheck = false;
    installPhase = ''touch "$out"'';
  };

  nfu-cli-smoke = pkgs.runCommand "nfu-cli-smoke" { } ''
    set -eu
    "${nfuPackage}/bin/nfu" --version | grep -qF "nfu ${nfuPackage.version}"
    "${nfuPackage}/bin/nfu" --help | grep -q "rollback"
    touch "$out"
  '';
}
