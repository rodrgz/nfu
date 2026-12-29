let
  lock = import ./lock.nix { };
  overlays = import ./overlays.nix;
  discovery = import ./discovery.nix (import ./channel-pkgs.nix);
in
{
  inherit (lock)
    emptyLock
    readLock
    resolveOverrides
    sanitizeLocked
    validateOverride
    ;
  inherit (overlays)
    mkChannelPkgs
    mkOverlay
    ;
  inherit (discovery)
    discoverExplicit
    discoverFromTarget
    discoverFromTargetReport
    isIndependentApp
    mkTagOverlay
    ;
}
