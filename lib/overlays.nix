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

  getAttrPath =
    pathStr: attrs:
    let
      parts = builtins.filter (p: builtins.isString p && p != "") (builtins.split "\\." pathStr);
      step =
        cur: key:
        if builtins.isAttrs cur && builtins.hasAttr key cur then
          cur.${key}
        else
          throw "nfu: attribute '${pathStr}' not found in fallback package set";
    in
    builtins.foldl' step attrs parts;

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
      excludedViolations = builtins.filter (attr: builtins.elem attr exclude) (
        builtins.attrNames activeOverrides
      );
    in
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
        lkgByHash = builtins.listToAttrs (
          builtins.concatLists (
            map (
              attr:
              let
                entry = activeOverrides.${attr};
              in
              if entry.source == "last-known-good" then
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
      in
      builtins.mapAttrs (
        attr: entry:
        if entry.source == "input" then
          getAttrPath attr inputPkgsByName.${entry.input}
        else
          getAttrPath attr lkgByHash.${entry.locked.narHash}
      ) activeOverrides;
in
{
  inherit
    mkChannelPkgs
    mkOverlay
    ;
}
