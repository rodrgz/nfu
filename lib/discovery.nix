# Keep discovery self-contained: this file is embedded inline in the Rust
# binary, where relative imports are unavailable. `channel` is channel-pkgs.nix.
channel:
let
  # Nixpkgs fixed-point / package-set API attributes (not installable packages).
  nixpkgsInternalAttrs = [
    "appendOverlays"
    "buildPackages"
    "callPackage"
    "config"
    "extend"
    "lib"
    "newScope"
    "override"
    "overlays"
    "pkgs"
    "pkgsCross"
    "pkgsHostTarget"
    "pkgsStatic"
    "stdenv"
    "system"
    "targetPackages"
  ];

  # Structural nixpkgs source subtrees that hold libraries, OS internals, or
  # pure data/theme/font assets rather than independent user applications.
  excludedSourceTrees = [
    "/pkgs/data/"
    "/pkgs/development/libraries/"
    "/pkgs/os-specific/"
  ];

  hasPrefix =
    prefix: str:
    let
      pLen = builtins.stringLength prefix;
      len = builtins.stringLength str;
    in
    len >= pLen && builtins.substring 0 pLen str == prefix;

  hasInfix = needle: haystack: builtins.length (builtins.split needle haystack) > 1;

  mkTagOverlay =
    _final: prev:
    let
      skipSet = builtins.listToAttrs (
        map (name: {
          inherit name;
          value = true;
        }) nixpkgsInternalAttrs
      );
    in
    builtins.mapAttrs (
      name: value:
      if builtins.hasAttr name skipSet then
        value
      else if builtins.isAttrs value && (value.type or null) == "derivation" then
        value
        // {
          __nfuAttr = name;
          __nfuCheckAttr = name;
        }
        // (
          if value ? fhs then
            {
              fhs =
                if builtins.isAttrs value.fhs && (value.fhs.type or null) == "derivation" then
                  value.fhs
                  // {
                    __nfuAttr = name;
                    __nfuCheckAttr = "${name}.fhs";
                  }
                else
                  value.fhs;
            }
          else
            { }
        )
      else
        value
    ) prev;

  getAttrPath =
    pathStr: attrs:
    let
      parts = builtins.filter (p: builtins.isString p && p != "") (builtins.split "\\." pathStr);
    in
    builtins.foldl' (
      cur: key:
      if cur != null && builtins.isAttrs cur && builtins.hasAttr key cur then cur.${key} else null
    ) attrs parts;

  safeDrvPath =
    pkg:
    let
      res = builtins.tryEval (
        if builtins.isString (pkg.drvPath or null) then
          builtins.unsafeDiscardStringContext pkg.drvPath
        else
          null
      );
    in
    if res.success then res.value else null;

  safeVersion =
    pkg:
    let
      res = builtins.tryEval (pkg.version or "");
    in
    if res.success && builtins.isString res.value then res.value else "";

  safeUnfree =
    pkg:
    let
      res = builtins.tryEval (pkg.meta.unfree or false);
    in
    if res.success && builtins.isBool res.value then res.value else false;

  safePosition =
    pkg:
    let
      res = builtins.tryEval (pkg.meta.position or "");
    in
    if res.success && builtins.isString res.value then res.value else "";

  safeMainProgram =
    pkg:
    let
      res = builtins.tryEval (pkg.meta.mainProgram or null);
    in
    if res.success && builtins.isString res.value && res.value != "" then res.value else null;

  isIndependentApp =
    pkg:
    let
      pos = safePosition pkg;
    in
    (safeMainProgram pkg) != null && !(builtins.any (tree: hasInfix tree pos) excludedSourceTrees);

  validAttr = value: builtins.isString value && value != "";

  tryTag = pkg: key: builtins.tryEval (pkg.${key} or null);

  failure =
    stage: pkg:
    let
      attr = tryTag pkg "__nfuAttr";
      checkAttr = tryTag pkg "__nfuCheckAttr";
    in
    {
      inherit stage;
      attr = if attr.success && validAttr attr.value then attr.value else null;
      checkAttr =
        if attr.success && validAttr attr.value && checkAttr.success then
          if checkAttr.value == null then
            attr.value
          else if validAttr checkAttr.value then
            checkAttr.value
          else
            null
        else
          null;
    };

  collected = packages: unresolved: { inherit packages unresolved; };

  mergeReports =
    reports:
    collected (builtins.concatMap (report: report.packages) reports) (
      builtins.concatMap (report: report.unresolved) reports
    );

  collectFromHomeConfig =
    hmCfg:
    let
      direct = builtins.tryEval (hmCfg.home.packages or [ ]);
      programs = builtins.tryEval (hmCfg.programs or { });
      # Home Manager reads every enabled program to compute home.packages. When
      # that evaluates, a program that throws is not part of the configuration:
      # it is an option that Home Manager removed.
      unreadable =
        stage: pkg:
        let
          issue = failure stage pkg;
        in
        collected [ ] (if direct.success && issue.attr == null then [ ] else [ issue ]);
      programResults = map (
        progName:
        let
          prog = builtins.tryEval programs.value.${progName};
          enabled = builtins.tryEval (prog.value.enable or false);
          pkg = builtins.tryEval (prog.value.package or null);
          isDrv = builtins.tryEval (builtins.isAttrs pkg.value && (pkg.value.type or null) == "derivation");
        in
        if !prog.success then
          unreadable "programs.${progName}" null
        else if !builtins.isAttrs prog.value then
          collected [ ] [ (failure "programs.${progName}" null) ]
        else if !enabled.success then
          unreadable "programs.${progName}.enable" (if pkg.success then pkg.value else null)
        else if !builtins.isBool enabled.value then
          collected [ ] [ (failure "programs.${progName}.enable" (if pkg.success then pkg.value else null)) ]
        else if !enabled.value then
          collected [ ] [ ]
        else if !pkg.success || !isDrv.success then
          collected [ ] [ (failure "programs.${progName}.package" (if pkg.success then pkg.value else null)) ]
        else
          collected (if isDrv.value then [ pkg.value ] else [ ]) [ ]
      ) (builtins.attrNames programs.value);
    in
    mergeReports [
      (
        if direct.success && builtins.isList direct.value then
          collected direct.value [ ]
        else
          collected [ ] [ (failure "home.packages" null) ]
      )
      (
        if programs.success && builtins.isAttrs programs.value then
          mergeReports programResults
        else
          collected [ ] [ (failure "programs" null) ]
      )
    ];

  collectCandidatePackages =
    cfg:
    let
      home = builtins.tryEval (cfg.home or { });
      users = builtins.tryEval (cfg.home-manager.users or { });
    in
    mergeReports [
      (
        if home.success && builtins.isAttrs home.value then
          if cfg ? home then collectFromHomeConfig cfg else collected [ ] [ ]
        else
          collected [ ] [ (failure "home" null) ]
      )
      (
        if users.success && builtins.isAttrs users.value then
          mergeReports (
            map (
              user:
              let
                result = builtins.tryEval users.value.${user};
              in
              if result.success && builtins.isAttrs result.value then
                collectFromHomeConfig result.value
              else
                collected [ ] [ (failure "home-manager.users.${user}" null) ]
            ) (builtins.attrNames users.value)
          )
        else
          collected [ ] [ (failure "home-manager.users" null) ]
      )
    ];

  buildPackageEntry =
    {
      pkgs,
      attr,
      discoveredCheckAttr ? null,
      policyOverrides ? { },
      # Set to false for a package that can't even be evaluated under tryEval.
      evaluable ? true,
    }:
    let
      userPolicy = policyOverrides.${attr} or { };
      userCheckAttr = userPolicy.checkAttr or null;
      checkAttr =
        if userCheckAttr != null && userCheckAttr != "" then
          userCheckAttr
        else if discoveredCheckAttr != null && discoveredCheckAttr != "" then
          discoveredCheckAttr
        else
          attr;
      baseRes = builtins.tryEval (getAttrPath attr pkgs);
      checkRes = builtins.tryEval (getAttrPath checkAttr pkgs);
      # A dry run evaluates both attributes, so both have to evaluate.
      evalOk =
        evaluable
        && baseRes.success
        && baseRes.value != null
        && (safeDrvPath baseRes.value) != null
        && checkRes.success
        && checkRes.value != null
        && (safeDrvPath checkRes.value) != null;
      drvPath = if evalOk then safeDrvPath checkRes.value else "";
      version = if evalOk then safeVersion baseRes.value else "";
      unfree = if evalOk then safeUnfree baseRes.value else false;
      allowLocalBuild =
        if builtins.hasAttr "allowLocalBuild" userPolicy && userPolicy.allowLocalBuild != null then
          userPolicy.allowLocalBuild
        else
          unfree || (discoveredCheckAttr != null && checkAttr == discoveredCheckAttr && checkAttr != attr);
    in
    {
      inherit
        attr
        checkAttr
        allowLocalBuild
        evalOk
        drvPath
        version
        ;
    };

  discoverExplicit =
    {
      pkgs,
      include ? [ ],
      policy ? { },
      discoveredChecks ? { },
      # Packages with an error that tryEval can't catch.
      unevaluable ? [ ],
    }:
    let
      sortedAttrs = builtins.attrNames (
        builtins.listToAttrs (
          map (attr: {
            name = attr;
            value = true;
          }) include
        )
      );
    in
    map (
      attr:
      buildPackageEntry {
        inherit pkgs attr;
        discoveredCheckAttr = discoveredChecks.${attr} or null;
        policyOverrides = policy;
        evaluable = !(builtins.elem attr unevaluable);
      }
    ) sortedAttrs;

  # Pure automatic discovery for a NixOS, nix-darwin, or Home Manager
  # evaluation object (`target` exposing `config`, `pkgs`, and optionally
  # `extendModules`). Uses strictly structural predicates (no hardcoded
  # package-name denylist); users declare host/session exclusions via `exclude`.
  discoverFromTargetReport =
    {
      target,
      mode ? "auto",
      include ? [ ],
      exclude ? [ ],
      policy ? { },
      primaryInput ? null,
    }:
    let
      targetPkgs = target.pkgs or target.config._module.args.pkgs;
    in
    if mode == "explicit" then
      {
        packages = discoverExplicit {
          pkgs = targetPkgs;
          inherit include policy;
        };
        unresolved = [ ];
        incomplete = false;
      }
    else
      let
        taggedTarget =
          if (target ? extendModules) && !(target.config ? home) then
            target.extendModules {
              modules = [
                {
                  nixpkgs.overlays = [ mkTagOverlay ];
                }
              ];
            }
          else if (target ? extendModules) && (target.config ? home) && (targetPkgs ? extend) then
            target.extendModules {
              modules = [
                (
                  { lib, ... }:
                  {
                    _module.args.pkgs = lib.mkForce (targetPkgs.extend mkTagOverlay);
                  }
                )
              ];
            }
          else
            target;
        taggedCfg = taggedTarget.config;
        candidateReport = collectCandidatePackages taggedCfg;
        rawCandidates = candidateReport.packages;
        excludeSet = builtins.listToAttrs (
          map (name: {
            inherit name;
            value = true;
          }) exclude
        );
        nixpkgsPath = builtins.tryEval (toString (targetPkgs.path or ""));
        rawPrimaryPkgs = channel.mkChannelPkgs primaryInput targetPkgs.stdenv.hostPlatform.system (
          channel.userConfig targetPkgs
        );

        evaluateCandidate =
          pkg:
          let
            attr = tryTag pkg "__nfuAttr";
            check = tryTag pkg "__nfuCheckAttr";
            checkAttr = if check.value == null then attr.value else check.value;
            mainProgram = builtins.tryEval (pkg.meta.mainProgram or null);
            position = builtins.tryEval (pkg.meta.position or "");
            drv = safeDrvPath pkg;
            upstream = builtins.tryEval (getAttrPath checkAttr rawPrimaryPkgs);
            upstreamDrv = safeDrvPath upstream.value;
            failed = stage: collected [ ] [ (failure stage pkg) ];
            absent = collected [ ] [ ];
          in
          if !attr.success || (attr.value != null && !validAttr attr.value) then
            failed "__nfuAttr"
          else if attr.value == null || builtins.hasAttr attr.value excludeSet then
            absent
          else if
            !mainProgram.success || (mainProgram.value != null && !builtins.isString mainProgram.value)
          then
            failed "meta.mainProgram"
          else if mainProgram.value == null || mainProgram.value == "" then
            absent
          else if !position.success || !builtins.isString position.value then
            failed "meta.position"
          else if builtins.any (tree: hasInfix tree position.value) excludedSourceTrees then
            absent
          else if !check.success || !validAttr checkAttr then
            failed "__nfuCheckAttr"
          else if drv == null then
            failed "drvPath"
          else if primaryInput != null && !upstream.success then
            failed "primary package"
          else if primaryInput != null && upstream.value != null && upstreamDrv == null then
            failed "primary drvPath"
          else if
            primaryInput == null && position.value != "" && (!nixpkgsPath.success || nixpkgsPath.value == "")
          then
            failed "nixpkgs.path"
          else if
            (
              if primaryInput != null then
                upstream.value != null && upstreamDrv == drv
              else
                position.value != "" && hasPrefix nixpkgsPath.value position.value
            )
          then
            collected
              [
                {
                  name = attr.value;
                  value = {
                    attr = attr.value;
                    inherit checkAttr;
                  };
                }
              ]
              [ ]
          else
            absent;

        evaluated = mergeReports (map evaluateCandidate rawCandidates);
        unresolved = builtins.filter (item: item.attr == null || !(builtins.hasAttr item.attr excludeSet)) (
          candidateReport.unresolved ++ evaluated.unresolved
        );

        explicitAdditions = map (attr: {
          name = attr;
          value = {
            inherit attr;
            checkAttr = null;
          };
        }) include;

        mergedByAttr = builtins.listToAttrs (evaluated.packages ++ explicitAdditions);
        sortedAttrs = builtins.sort builtins.lessThan (builtins.attrNames mergedByAttr);
      in
      {
        packages = map (
          attr:
          let
            item = mergedByAttr.${attr};
          in
          buildPackageEntry {
            pkgs = targetPkgs;
            inherit attr;
            discoveredCheckAttr = item.checkAttr;
            policyOverrides = policy;
          }
        ) sortedAttrs;
        inherit unresolved;
        incomplete = unresolved != [ ];
      };

  discoverFromTarget = args: (discoverFromTargetReport args).packages;
in
{
  inherit
    discoverExplicit
    discoverFromTarget
    discoverFromTargetReport
    isIndependentApp
    mkTagOverlay
    ;
}
