# How nfu imports the nixpkgs of a fallback. overlays.nix imports this file, and
# discovery.nix receives it as an argument, because the binary embeds both.
let
  same =
    a: b:
    let
      result = builtins.tryEval (a == b);
    in
    result.success && result.value;
in
{
  # The settings in `pkgs.config` that differ from the defaults of its nixpkgs:
  # what the user set. Another revision has its own defaults, and forwarding
  # these ones could rebuild all of its packages.
  userConfig =
    pkgs:
    let
      config = pkgs.config or { };
      # A hand-made package set has no `path`, so no defaults to compare with.
      defaults =
        if pkgs ? path then
          (import pkgs.path {
            localSystem.system = pkgs.stdenv.hostPlatform.system;
            config = { };
            overlays = [ ];
          }).config
        else
          { };
    in
    removeAttrs config (
      builtins.filter (name: defaults ? ${name} && same config.${name} defaults.${name}) (
        builtins.attrNames config
      )
    );

  mkChannelPkgs =
    src: system: config:
    import src {
      localSystem.system = system;
      inherit config;
    };
}
