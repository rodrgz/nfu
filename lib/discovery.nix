let
  # Keep discovery self-contained: this file is embedded inline in the Rust
  # binary, where relative imports are unavailable.
  mkChannelPkgs =
    src: system: prevConfig:
    import src {
      localSystem.system = system;
      config = {
        allowUnfree = prevConfig.allowUnfree or false;
        permittedInsecurePackages = prevConfig.permittedInsecurePackages or [ ];
      }
      // (
        if prevConfig ? allowUnfreePredicate then { inherit (prevConfig) allowUnfreePredicate; } else { }
      );
    };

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
        let
          hasFhs = (value ? fhs) && builtins.isAttrs value.fhs && (value.fhs.type or null) == "derivation";
        in
        value
        // {
          __nfuAttr = name;
          __nfuCheckAttr = name;
        }
        // (
          if hasFhs then
            {
              fhs = value.fhs // {
                __nfuAttr = name;
                __nfuCheckAttr = "${name}.fhs";
              };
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
      res = builtins.tryEval (builtins.unsafeDiscardStringContext (builtins.toString pkg.drvPath));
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

  collectFromHomeConfig =
    hmCfg:
    let
      directRes = builtins.tryEval (hmCfg.home.packages or [ ]);
      directValid = directRes.success && builtins.isList directRes.value;
      directPackages = if directValid then directRes.value else [ ];
      programsRes = builtins.tryEval (hmCfg.programs or { });
      programsValid = programsRes.success && builtins.isAttrs programsRes.value;
      programs = if programsValid then programsRes.value else { };
      programResults = map (
        progName:
        let
          enabledRes = builtins.tryEval (programs.${progName}.enable or false);
          pkgRes = builtins.tryEval (programs.${progName}.package or null);
        in
        if enabledRes.success && enabledRes.value == true then
          if !pkgRes.success then
            {
              packages = [ ];
              incomplete = true;
            }
          else if builtins.isAttrs pkgRes.value && (pkgRes.value.type or null) == "derivation" then
            {
              packages = [ pkgRes.value ];
              incomplete = false;
            }
          else
            {
              packages = [ ];
              incomplete = false;
            }
        else
          {
            packages = [ ];
            incomplete = false;
          }
      ) (builtins.attrNames programs);
      programPackages = builtins.concatLists (map (r: r.packages) programResults);
      programIncomplete = builtins.any (r: r.incomplete) programResults;
    in
    {
      packages = directPackages ++ programPackages;
      incomplete = (!directValid) || (!programsValid) || programIncomplete;
    };

  collectCandidatePackages =
    cfg:
    let
      standalone =
        if (cfg ? home) && builtins.isAttrs cfg.home then
          collectFromHomeConfig cfg
        else
          {
            packages = [ ];
            incomplete = false;
          };
      embedded =
        let
          hmRes = builtins.tryEval (cfg.home-manager.users or { });
        in
        if hmRes.success && builtins.isAttrs hmRes.value then
          let
            userResults = map (user: collectFromHomeConfig hmRes.value.${user}) (
              builtins.attrNames hmRes.value
            );
          in
          {
            packages = builtins.concatLists (map (r: r.packages) userResults);
            incomplete = builtins.any (r: r.incomplete) userResults;
          }
        else
          {
            packages = [ ];
            incomplete = !hmRes.success;
          };
    in
    {
      packages = standalone.packages ++ embedded.packages;
      incomplete = standalone.incomplete || embedded.incomplete;
    };

  buildPackageEntry =
    {
      pkgs,
      attr,
      discoveredCheckAttr ? null,
      policyOverrides ? { },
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
      evalOk =
        baseRes.success
        && baseRes.value != null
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
        policyOverrides = policy;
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
        nixpkgsPathStr = toString targetPkgs.path;
        rawPrimaryPkgs =
          if primaryInput != null then
            mkChannelPkgs primaryInput targetPkgs.stdenv.hostPlatform.system (targetPkgs.config or { })
          else
            null;

        isUpstreamPackage =
          attr: checkAttr: pkg:
          if rawPrimaryPkgs != null then
            let
              upstreamRes = builtins.tryEval (getAttrPath checkAttr rawPrimaryPkgs);
              upstreamDrv =
                if upstreamRes.success && upstreamRes.value != null then safeDrvPath upstreamRes.value else null;
              pkgDrv = safeDrvPath pkg;
            in
            upstreamDrv != null && pkgDrv != null && upstreamDrv == pkgDrv
          else
            let
              pos = safePosition pkg;
            in
            pos != "" && hasPrefix nixpkgsPathStr pos;

        candidateEvaluations = map (
          pkg:
          let
            attrRes = builtins.tryEval (pkg.__nfuAttr or null);
            checkRes = builtins.tryEval (pkg.__nfuCheckAttr or null);
          in
          if !(attrRes.success) then
            {
              items = [ ];
              incomplete = true;
            }
          else if attrRes.value == null then
            {
              items = [ ];
              incomplete = false;
            }
          else
            let
              attr = attrRes.value;
              checkAttr = if checkRes.success && checkRes.value != null then checkRes.value else attr;
            in
            if builtins.hasAttr attr excludeSet then
              {
                items = [ ];
                incomplete = false;
              }
            else
              let
                mainProgTry = builtins.tryEval (pkg.meta.mainProgram or null);
                posTry = builtins.tryEval (pkg.meta.position or "");
                drvTry = builtins.tryEval (builtins.unsafeDiscardStringContext (builtins.toString pkg.drvPath));
                upstreamEvalOk =
                  if rawPrimaryPkgs == null then
                    true
                  else
                    let
                      upRes = builtins.tryEval (getAttrPath checkAttr rawPrimaryPkgs);
                    in
                    upRes.success
                    && (
                      upRes.value == null
                      || (builtins.tryEval (
                        builtins.unsafeDiscardStringContext (builtins.toString upRes.value.drvPath)
                      )).success
                    );
                evalIncomplete = !(mainProgTry.success && posTry.success && drvTry.success && upstreamEvalOk);
              in
              if evalIncomplete then
                {
                  items = [ ];
                  incomplete = true;
                }
              else if !(isIndependentApp pkg) then
                {
                  items = [ ];
                  incomplete = false;
                }
              else if !(isUpstreamPackage attr checkAttr pkg) then
                {
                  items = [ ];
                  incomplete = false;
                }
              else
                {
                  items = [
                    {
                      name = attr;
                      value = {
                        inherit attr checkAttr;
                      };
                    }
                  ];
                  incomplete = false;
                }
        ) rawCandidates;

        discoveredList = builtins.concatLists (map (entry: entry.items) candidateEvaluations);
        candidateIncomplete =
          candidateReport.incomplete || (builtins.any (entry: entry.incomplete) candidateEvaluations);

        explicitAdditions = map (attr: {
          name = attr;
          value = {
            inherit attr;
            checkAttr = null;
          };
        }) include;

        mergedByAttr = builtins.listToAttrs (discoveredList ++ explicitAdditions);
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
        incomplete = candidateIncomplete;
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
