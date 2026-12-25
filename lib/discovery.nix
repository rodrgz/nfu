let
  overlaysLib = import ./overlays.nix;

  # Conservative default exclusions so automatic discovery focuses on
  # independent user applications and never swaps system libraries, drivers,
  # desktop/WM infrastructure, core shells, or coupled dev toolchains.
  defaultExclude = [
    # Wayland/X11 compositors, shells, bars, lockers, portals, desktop helpers
    "adw-gtk3"
    "cage"
    "cliphist"
    "ddcutil"
    "dms"
    "dragon-drop"
    "dunst"
    "fuzzel"
    "grim"
    "hyprland"
    "kanshi"
    "libnotify"
    "lswt"
    "mako"
    "mpvpaper"
    "niri"
    "pavucontrol"
    "pinentry-gnome3"
    "playerctl"
    "polkit_gnome"
    "river"
    "river-classic"
    "rofi"
    "rofi-rbw"
    "shared-mime-info"
    "slurp"
    "swappy"
    "sway"
    "sway-contrib"
    "swaybg"
    "swayidle"
    "swaylock"
    "waybar"
    "wf-recorder"
    "wideriver"
    "wl-clipboard"
    "wlr-randr"
    "wluma"
    "wofi"
    "xdg-user-dirs"
    "xdg-utils"
    "xwayland-satellite"
    "ydotool"

    # System libraries, core shells, VCS, Nix tooling, secrets, terminals, containers
    "alacritty"
    "bash"
    "bashInteractive"
    "deadnix"
    "dix"
    "distrobox"
    "docker"
    "ffmpeg"
    "fish"
    "foot"
    "git"
    "git-lfs"
    "gitFull"
    "glib"
    "glibc"
    "gnupg"
    "imagemagick"
    "kitty"
    "libsecret"
    "man"
    "man-db"
    "networkmanager"
    "nfu"
    "nil"
    "nix"
    "nix-index"
    "nix-output-monitor"
    "nixfmt"
    "nushell"
    "openssh"
    "pass"
    "podman"
    "qemu"
    "rbw"
    "starship"
    "statix"
    "tailscale"
    "tmux"
    "wezterm"
    "zellij"
    "zlib"
    "zsh"

    # Coupled dev toolchains and compilers
    "cargo"
    "clang"
    "gcc"
    "go"
    "google-java-format"
    "gradle"
    "jdk"
    "jdt-language-server"
    "maven"
    "nodejs"
    "nodejs_latest"
    "pnpm"
    "python3"
    "quarkus"
    "rustc"
    "temurin-bin-25"
    "yarn"

    # Themes, icons, cursors, fonts
    "capitaine-cursors"
    "nerd-fonts"
    "noto-fonts"
    "papirus-icon-theme"
  ];

  defaultExcludePnameSuffixes = [
    "-cursors"
    "-font"
    "-fonts"
    "-icon-theme"
    "-theme"
  ];

  internalNixpkgsAttrs = [
    "appendOverlays"
    "buildPackages"
    "callPackage"
    "config"
    "extend"
    "inputs"
    "lib"
    "master"
    "newScope"
    "nfu"
    "override"
    "overlays"
    "pkgs"
    "pkgsCross"
    "pkgsHostTarget"
    "pkgsStatic"
    "stable"
    "stdenv"
    "system"
    "targetPackages"
    "unstable"
  ];

  hasSuffix =
    suffix: str:
    let
      sLen = builtins.stringLength suffix;
      len = builtins.stringLength str;
    in
    len >= sLen && builtins.substring (len - sLen) sLen str == suffix;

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
        }) internalNixpkgsAttrs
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

  safePname =
    pkg:
    let
      res = builtins.tryEval (pkg.pname or "");
    in
    if res.success && builtins.isString res.value then res.value else "";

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
    if res.success && builtins.isString res.value then res.value else null;

  safeOutputs =
    pkg:
    let
      res = builtins.tryEval (pkg.outputs or [ ]);
    in
    if res.success && builtins.isList res.value then res.value else [ ];

  isSystemLibrary =
    pkg:
    let
      mainProgram = safeMainProgram pkg;
      outputs = safeOutputs pkg;
      pos = safePosition pkg;
      hasDevOrStatic = builtins.elem "dev" outputs || builtins.elem "static" outputs;
    in
    (mainProgram == null && hasDevOrStatic) || hasInfix "/pkgs/development/libraries/" pos;

  collectFromHomeConfig =
    hmCfg:
    let
      directPackages =
        let
          res = builtins.tryEval (hmCfg.home.packages or [ ]);
        in
        if res.success && builtins.isList res.value then res.value else [ ];
      programs =
        let
          res = builtins.tryEval (hmCfg.programs or { });
        in
        if res.success && builtins.isAttrs res.value then res.value else { };
      programPackages = builtins.concatLists (
        map (
          progName:
          let
            enabledRes = builtins.tryEval (programs.${progName}.enable or false);
            pkgRes = builtins.tryEval (programs.${progName}.package or null);
          in
          if
            enabledRes.success
            && enabledRes.value == true
            && pkgRes.success
            && builtins.isAttrs pkgRes.value
            && (pkgRes.value.type or null) == "derivation"
          then
            [ pkgRes.value ]
          else
            [ ]
        ) (builtins.attrNames programs)
      );
    in
    directPackages ++ programPackages;

  collectCandidatePackages =
    cfg:
    let
      fromStandaloneHome =
        if (cfg ? home) && builtins.isAttrs cfg.home then collectFromHomeConfig cfg else [ ];
      fromEmbeddedHome =
        let
          hmRes = builtins.tryEval (cfg.home-manager.users or { });
        in
        if hmRes.success && builtins.isAttrs hmRes.value then
          builtins.concatLists (
            map (user: collectFromHomeConfig hmRes.value.${user}) (builtins.attrNames hmRes.value)
          )
        else
          [ ];
    in
    fromStandaloneHome ++ fromEmbeddedHome;

  buildPackageEntry =
    {
      pkgs,
      attr,
      checkAttr ? attr,
      policyOverrides ? { },
    }:
    let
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
      userPolicy = policyOverrides.${attr} or { };
      allowLocalBuild =
        if builtins.hasAttr "allowLocalBuild" userPolicy && userPolicy.allowLocalBuild != null then
          userPolicy.allowLocalBuild
        else
          unfree || (checkAttr != attr);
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
      sortedAttrs = builtins.sort builtins.lessThan include;
    in
    map (
      attr:
      let
        p = policy.${attr} or { };
      in
      buildPackageEntry {
        inherit pkgs attr;
        checkAttr = p.checkAttr or attr;
        policyOverrides = policy;
      }
    ) sortedAttrs;

  # Pure automatic discovery for a NixOS, nix-darwin, or Home Manager
  # evaluation object (`cfg` that exposes `config`, `pkgs`, and optionally
  # `extendModules`).
  discoverFromTarget =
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
      discoverExplicit {
        pkgs = targetPkgs;
        inherit include policy;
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
        rawCandidates = collectCandidatePackages taggedCfg;
        excludeSet = builtins.listToAttrs (
          map (name: {
            inherit name;
            value = true;
          }) (defaultExclude ++ exclude)
        );
        nixpkgsPathStr = toString targetPkgs.path;
        rawPrimaryPkgs =
          if primaryInput != null then
            overlaysLib.mkChannelPkgs primaryInput targetPkgs.stdenv.hostPlatform.system (
              targetPkgs.config or { }
            )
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

        isExcludedByPname =
          pkg:
          let
            pname = safePname pkg;
          in
          builtins.any (suffix: hasSuffix suffix pname) defaultExcludePnameSuffixes;

        discoveredList = builtins.concatLists (
          map (
            pkg:
            let
              attrRes = builtins.tryEval (pkg.__nfuAttr or null);
              checkRes = builtins.tryEval (pkg.__nfuCheckAttr or null);
            in
            if !(attrRes.success) || attrRes.value == null then
              [ ]
            else
              let
                attr = attrRes.value;
                checkAttr = if checkRes.success && checkRes.value != null then checkRes.value else attr;
              in
              if builtins.hasAttr attr excludeSet then
                [ ]
              else if isExcludedByPname pkg || isSystemLibrary pkg then
                [ ]
              else if !(isUpstreamPackage attr checkAttr pkg) then
                [ ]
              else
                [
                  {
                    name = attr;
                    value = {
                      inherit attr checkAttr;
                    };
                  }
                ]
          ) rawCandidates
        );

        explicitAdditions = map (attr: {
          name = attr;
          value = {
            inherit attr;
            checkAttr = (policy.${attr} or { }).checkAttr or attr;
          };
        }) include;

        # Explicit additions override auto-discovered checkAttr if both exist.
        mergedByAttr = builtins.listToAttrs (discoveredList ++ explicitAdditions);
        sortedAttrs = builtins.sort builtins.lessThan (builtins.attrNames mergedByAttr);
      in
      map (
        attr:
        let
          item = mergedByAttr.${attr};
          userCheckAttr = (policy.${attr} or { }).checkAttr or null;
        in
        buildPackageEntry {
          pkgs = targetPkgs;
          inherit attr;
          checkAttr = if userCheckAttr != null then userCheckAttr else item.checkAttr;
          policyOverrides = policy;
        }
      ) sortedAttrs;
in
{
  inherit
    defaultExclude
    defaultExcludePnameSuffixes
    discoverExplicit
    discoverFromTarget
    mkTagOverlay
    ;
}
