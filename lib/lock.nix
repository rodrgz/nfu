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

  allowedRootFields = [
    "version"
    "overrides"
    "targets"
  ];

  allowedTargetFields = [
    "overrides"
  ];

  commonOverrideFields = [
    "source"
    "reason"
    "detail"
    "candidateNixpkgsRev"
  ];

  allowedInputOverrideFields = commonOverrideFields ++ [ "input" ];
  allowedReleaseOverrideFields = commonOverrideFields ++ [ "locked" ];
  allowedLkgOverrideFields = commonOverrideFields ++ [
    "locked"
    "approvedCommit"
  ];

  unicodeWhitespace = builtins.fromJSON ''
    ["\u0009","\u000a","\u000b","\u000c","\u000d","\u0020","\u0085","\u00a0","\u1680","\u2000","\u2001","\u2002","\u2003","\u2004","\u2005","\u2006","\u2007","\u2008","\u2009","\u200a","\u2028","\u2029","\u202f","\u205f","\u3000"]
  '';

  unicodeWhitespaceEmpty = map (_: "") unicodeWhitespace;

  isNonEmptyString = value: builtins.isString value && value != "";

  isNonBlankString =
    value:
    builtins.isString value
    && builtins.replaceStrings unicodeWhitespace unicodeWhitespaceEmpty value != "";

  assertAllowedKeys =
    path: allowed: attrs:
    let
      unknown = builtins.filter (k: !(builtins.elem k allowed)) (builtins.attrNames attrs);
    in
    if unknown != [ ] then
      let
        key = builtins.head unknown;
        fieldPath = if path == "" then key else "${path}.${key}";
      in
      throw "nfu.lock: unexpected field '${fieldPath}'"
    else
      attrs;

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

  validateOverrideAt =
    path: name: entry:
    if !(builtins.isAttrs entry) then
      throw "nfu.lock: override '${name}' must be an object"
    else if !(builtins.hasAttr "source" entry) || !(isNonEmptyString entry.source) then
      throw "nfu.lock: override '${name}' is missing 'source'"
    else if entry.source == "input" then
      let
        checked = validateCommonFields name (assertAllowedKeys path allowedInputOverrideFields entry);
      in
      if !(builtins.hasAttr "input" checked) || !(isNonBlankString checked.input) then
        throw "nfu.lock: override '${name}' with source 'input' must specify non-empty 'input'"
      else
        checked
    else if entry.source == "release" then
      let
        checked = validateCommonFields name (assertAllowedKeys path allowedReleaseOverrideFields entry);
        checkedLocked =
          if builtins.hasAttr "locked" checked && builtins.isAttrs checked.locked then
            assertAllowedKeys "${path}.locked" allowedLockedFields checked.locked
          else
            checked.locked or null;
        sanitized = sanitizeLocked name checkedLocked;
      in
      if !(isNonEmptyString (sanitized.rev or null)) then
        throw "nfu.lock: release override '${name}' requires a locked rev"
      else
        checked
        // {
          locked = sanitized;
        }
    else if entry.source == "last-known-good" then
      let
        checked = validateCommonFields name (assertAllowedKeys path allowedLkgOverrideFields entry);
        checkedLocked =
          if builtins.hasAttr "locked" checked && builtins.isAttrs checked.locked then
            assertAllowedKeys "${path}.locked" allowedLockedFields checked.locked
          else
            checked.locked or null;
      in
      if
        builtins.hasAttr "approvedCommit" checked
        && checked.approvedCommit != null
        && !(builtins.isString checked.approvedCommit)
      then
        throw "nfu.lock: override '${name}' field 'approvedCommit' must be a string or null"
      else
        checked
        // {
          locked = sanitizeLocked name checkedLocked;
        }
    else
      throw "nfu.lock: override '${name}' has unsupported source '${entry.source}' (expected 'input', 'release' or 'last-known-good')";

  validateOverride = name: entry: validateOverrideAt "overrides.${name}" name entry;

  validateOverridesMap =
    context: overrides:
    if !(builtins.isAttrs overrides) then
      throw "nfu.lock: '${context}' must be an object"
    else
      builtins.mapAttrs (name: entry: validateOverrideAt "${context}.${name}" name entry) overrides;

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
      checkedRaw =
        if !(builtins.isAttrs raw) then
          throw "nfu.lock: root must be an object"
        else
          assertAllowedKeys "" allowedRootFields raw;
      version =
        if !(builtins.hasAttr "version" checkedRaw) then
          throw "nfu.lock: missing 'version' (expected 1)"
        else
          checkedRaw.version;
      overrides = validateOverridesMap "overrides" (checkedRaw.overrides or { });
      rawTargets = checkedRaw.targets or { };
      targets =
        if !(builtins.isAttrs rawTargets) then
          throw "nfu.lock: 'targets' must be an object"
        else
          builtins.mapAttrs (
            targetName: targetEntry:
            if !(builtins.isAttrs targetEntry) then
              throw "nfu.lock: target '${targetName}' must be an object"
            else
              let
                checkedTarget = assertAllowedKeys "targets.${targetName}" allowedTargetFields targetEntry;
              in
              builtins.seq checkedTarget {
                overrides = validateOverridesMap "targets.${targetName}.overrides" (
                  checkedTarget.overrides or { }
                );
              }
          ) rawTargets;
    in
    if !(builtins.isInt version) then
      throw "nfu.lock: unsupported version (expected integer 1)"
    else if version != 1 then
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
