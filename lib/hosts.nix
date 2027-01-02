# One target per host of a flake: `hosts self` has an entry `{ attr = ...; }`
# for each name in the configuration sections of `self`. It reads the names
# only, so a host that does not evaluate cannot make it fail.
self:
let
  sections = [
    "nixosConfigurations"
    "darwinConfigurations"
    "homeConfigurations"
  ];

  # Quotes as format_attr in src/transaction/init.rs does: nfu keys its build
  # history by this string.
  formatAttr =
    section: name:
    if builtins.match "[A-Za-z_][A-Za-z0-9_-]*" name != null then
      "${section}.${name}"
    else
      "${section}.${builtins.toJSON name}";

  byName = builtins.groupBy (host: host.name) (
    builtins.concatMap (
      section: map (name: { inherit name section; }) (builtins.attrNames (self.${section} or { }))
    ) sections
  );

  repeated = builtins.filter (name: builtins.length byName.${name} > 1) (builtins.attrNames byName);

  describeRepeated =
    name:
    "  ${builtins.toJSON name} is in ${
        builtins.concatStringsSep " and " (map (host: host.section) byName.${name})
      }\n";
in
if repeated != [ ] then
  throw ''
    nfu.lib.hosts: a host name can be in one section only:
    ${builtins.concatStringsSep "" (map describeRepeated repeated)}Pass only one section, as in `nfu.lib.hosts { inherit (self) nixosConfigurations; }`, or remove the name from all sections but one before passing them and add the other entries by hand under new names, as in `// { other-name.attr = "homeConfigurations.name"; }`.''
else
  builtins.mapAttrs (name: found: { attr = formatAttr (builtins.head found).section name; }) byName
