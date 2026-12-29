{
  lib ? null,
}:
let
  emptyLock = {
    version = 1;
    overrides = { };
  };

  allowedLockedFields = [
    "type"
    "owner"
    "repo"
    "rev"
    "narHash"
    "url"
    "host"
    "dir"
    "ref"
    "path"
  ];

  isNonEmptyString = value: builtins.isString value && value != "";

  isNonBlankString = value: builtins.isString value && builtins.match "[ \t\r\n]*" value == null;

  validReasons = [
    "cache-miss"
    "build-failure"
    "eval-failure"
  ];

  validateCommonFields =
    name: entry:
    if
      builtins.hasAttr "reason" entry
      && (!(builtins.isString entry.reason) || !(builtins.elem entry.reason validReasons))
    then
      throw "nfu.lock: override '${name}' has invalid 'reason'"
    else if builtins.hasAttr "detail" entry && !(builtins.isString entry.detail) then
      throw "nfu.lock: override '${name}' field 'detail' must be a string"
    else if
      builtins.hasAttr "candidateNixpkgsRev" entry
      && entry.candidateNixpkgsRev != null
      && !(builtins.isString entry.candidateNixpkgsRev)
    then
      throw "nfu.lock: override '${name}' field 'candidateNixpkgsRev' must be a string or null"
    else
      entry;

  sanitizeLocked =
    name: locked:
    if !(builtins.isAttrs locked) then
      throw "nfu.lock: override '${name}' must provide an attribute set in 'locked'"
    else
      let
        presentKeys = builtins.filter (
          key: builtins.hasAttr key locked && isNonEmptyString locked.${key}
        ) allowedLockedFields;
        sanitized = builtins.listToAttrs (
          map (key: {
            name = key;
            value = locked.${key};
          }) presentKeys
        );
      in
      if !(builtins.hasAttr "type" sanitized) then
        throw "nfu.lock: override '${name}' locked source is missing non-empty 'type'"
      else if !(builtins.hasAttr "narHash" sanitized) then
        throw "nfu.lock: override '${name}' locked source is missing non-empty 'narHash' (required for pure evaluation)"
      else if
        (builtins.elem sanitized.type [
          "github"
          "gitlab"
          "sourcehut"
        ])
        && (
          !(builtins.hasAttr "owner" sanitized)
          || !(builtins.hasAttr "repo" sanitized)
          || !(builtins.hasAttr "rev" sanitized)
        )
      then
        throw "nfu.lock: override '${name}' locked ${sanitized.type} source must include 'owner', 'repo', and 'rev'"
      else if sanitized.type == "path" && !(sanitized ? path) then
        throw "nfu.lock: override '${name}' locked path source must include 'path'"
      else if sanitized.type == "git" && (!(sanitized ? url) || !(sanitized ? rev)) then
        throw "nfu.lock: override '${name}' locked git source must include 'url' and 'rev'"
      else if sanitized.type == "tarball" && !(builtins.hasAttr "url" sanitized) then
        throw "nfu.lock: override '${name}' locked tarball source must include 'url'"
      else
        sanitized;

  validateOverride =
    name: entry:
    if !(builtins.isAttrs entry) then
      throw "nfu.lock: override '${name}' must be an object"
    else if !(builtins.hasAttr "source" entry) || !(isNonEmptyString entry.source) then
      throw "nfu.lock: override '${name}' is missing 'source'"
    else
      let
        checked = validateCommonFields name entry;
      in
      if checked.source == "input" then
        if !(builtins.hasAttr "input" checked) || !(isNonBlankString checked.input) then
          throw "nfu.lock: override '${name}' with source 'input' must specify non-empty 'input'"
        else
          checked
      else if checked.source == "release" && !(isNonEmptyString (checked.locked.rev or null)) then
        throw "nfu.lock: release override '${name}' requires a locked rev"
      else if
        checked.source == "last-known-good"
        && builtins.hasAttr "approvedCommit" checked
        && checked.approvedCommit != null
        && !(builtins.isString checked.approvedCommit)
      then
        throw "nfu.lock: override '${name}' field 'approvedCommit' must be a string or null"
      else if checked.source == "last-known-good" || checked.source == "release" then
        checked
        // {
          locked = sanitizeLocked name (checked.locked or null);
        }
      else
        throw "nfu.lock: override '${name}' has unsupported source '${checked.source}' (expected 'input', 'release' or 'last-known-good')";

  validateOverridesMap =
    context: overrides:
    if !(builtins.isAttrs overrides) then
      throw "nfu.lock: '${context}' must be an object"
    else
      builtins.mapAttrs validateOverride overrides;

  readLock =
    lockFile:
    let
      raw =
        if builtins.isAttrs lockFile then
          lockFile
        else if builtins.isPath lockFile || builtins.isString lockFile then
          builtins.fromJSON (builtins.readFile lockFile)
        else
          throw "nfu.lock: lockFile must be a path, string, or parsed attribute set";
      version = raw.version or null;
      overrides = validateOverridesMap "overrides" (raw.overrides or { });
      rawTargets = raw.targets or { };
      targets =
        if !(builtins.isAttrs rawTargets) then
          throw "nfu.lock: 'targets' must be an object"
        else
          builtins.mapAttrs (
            targetName: targetEntry:
            if !(builtins.isAttrs targetEntry) then
              throw "nfu.lock: target '${targetName}' must be an object"
            else
              targetEntry
              // {
                overrides = validateOverridesMap "targets.${targetName}.overrides" (targetEntry.overrides or { });
              }
          ) rawTargets;
    in
    if version != 1 then
      throw "nfu.lock: unsupported version '${toString version}' (expected 1)"
    else
      let
        validated = {
          inherit version overrides targets;
        };
      in
      builtins.deepSeq validated validated;

  resolveOverrides =
    {
      lock,
      target ? null,
    }:
    let
      globalOverrides = lock.overrides or { };
      targetOverrides =
        if target != null && builtins.hasAttr target (lock.targets or { }) then
          lock.targets.${target}.overrides or { }
        else
          { };
    in
    globalOverrides // targetOverrides;
in
{
  inherit
    allowedLockedFields
    emptyLock
    readLock
    resolveOverrides
    sanitizeLocked
    validateOverride
    ;
}
