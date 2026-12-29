let
  lockLib = import ./lock.nix { };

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

  hasPrefix =
    prefix: str:
    let
      pLen = builtins.stringLength prefix;
    in
    builtins.stringLength str >= pLen && builtins.substring 0 pLen str == prefix;

  # At the root, return only changed keys. Below it, keep the original
  # siblings and replace selected leaves without traversing derivations.
  patchPackages =
    prev: paths:
    builtins.mapAttrs (
      key: group:
      let
        first = builtins.head group;
      in
      if builtins.length first.parts == 1 then
        first.value
      else if builtins.hasAttr key prev && !(builtins.isAttrs prev.${key}) then
        throw "nfu: cannot apply nested override under non-attribute-set '${key}'"
      else
        let
          siblings = prev.${key} or { };
          children = map (path: path // { parts = builtins.tail path.parts; }) group;
        in
        siblings // patchPackages siblings children
    ) (builtins.groupBy (path: builtins.head path.parts) paths);

  mkOverlay =
    {
      inputs,
      lockFile,
      target ? null,
      exclude ? [ ],
      fetchTree ? builtins.fetchTree,
    }:
    let
      lock = lockLib.readLock lockFile;
      activeOverrides = lockLib.resolveOverrides { inherit lock target; };
      names = builtins.attrNames activeOverrides;
      splitPath = name: builtins.filter builtins.isString (builtins.split "\\." name);
      validatePath =
        name:
        let
          visit =
            prefix: parts:
            let
              key = builtins.head parts;
              parent = if prefix == "" then key else "${prefix}.${key}";
            in
            if key == "" then
              throw "nfu: empty component in override '${name}'"
            else if builtins.length parts == 1 then
              true
            else if builtins.hasAttr parent activeOverrides then
              throw "nfu: conflicting overrides '${parent}' and '${name}'"
            else
              visit parent (builtins.tail parts);
        in
        visit "" (splitPath name);
      isExcluded = attr: builtins.any (ex: attr == ex || hasPrefix "${ex}." attr) exclude;
      excludedViolations = builtins.filter isExcluded names;
    in
    assert builtins.all validatePath names;
    if excludedViolations != [ ] then
      throw "nfu: lockFile overrides excluded package(s): ${builtins.concatStringsSep ", " excludedViolations}"
    else if activeOverrides == { } then
      _final: _prev: { }
    else
      _final: prev:
      let
        system = prev.stdenv.hostPlatform.system;
        prevConfig = prev.config or { };

        # Collect distinct input names referenced by "input" overrides.
        inputNames = builtins.attrNames (
          builtins.listToAttrs (
            builtins.concatLists (
              map (
                attr:
                let
                  entry = activeOverrides.${attr};
                in
                if entry.source == "input" then
                  [
                    {
                      name = entry.input;
                      value = true;
                    }
                  ]
                else
                  [ ]
              ) (builtins.attrNames activeOverrides)
            )
          )
        );

        inputPkgsByName = builtins.listToAttrs (
          map (inputName: {
            name = inputName;
            value =
              if !(builtins.hasAttr inputName inputs) then
                throw "nfu: flake input '${inputName}' referenced by nfu.lock was not passed to nfu.lib.mkOverlay"
              else
                mkChannelPkgs inputs.${inputName} system prevConfig;
          }) inputNames
        );

        # Memoize historical nixpkgs imports by narHash so multiple overrides
        # pinned to the same revision share a single package set evaluation.
        pinnedByHash = builtins.listToAttrs (
          builtins.concatLists (
            map (
              attr:
              let
                entry = activeOverrides.${attr};
              in
              if entry.source != "input" then
                [
                  {
                    name = entry.locked.narHash;
                    value = mkChannelPkgs (fetchTree entry.locked) system prevConfig;
                  }
                ]
              else
                [ ]
            ) (builtins.attrNames activeOverrides)
          )
        );
        resolve =
          attr:
          let
            entry = activeOverrides.${attr};
            source =
              if entry.source == "input" then
                inputPkgsByName.${entry.input}
              else
                pinnedByHash.${entry.locked.narHash};
            parts = splitPath attr;
            package = builtins.foldl' (
              current: key: current.${key} or (throw "nfu: attribute '${attr}' not found in fallback package set")
            ) source parts;
          in
          {
            inherit parts;
            # A passthru marker leaves the derivation unchanged and lets the CLI
            # verify that the target actually consumed the selected overlay.
            value =
              if !(builtins.isAttrs package) then
                package
              else if entry.source == "input" then
                package
                // {
                  passthru = (package.passthru or { }) // {
                    nfuInput = entry.input;
                  };
                }
              else
                package
                // {
                  passthru =
                    (package.passthru or { })
                    // {
                      nfuNarHash = entry.locked.narHash;
                    }
                    // (
                      if entry.locked ? rev then
                        {
                          nfuRevision = entry.locked.rev;
                        }
                      else
                        { }
                    );
                };
          };
      in
      patchPackages prev (map resolve names);
in
{
  inherit
    mkChannelPkgs
    mkOverlay
    ;
}
