let
  lock = import ./lock.nix { };
  overlays = import ./overlays.nix;
  discovery = import ./discovery.nix;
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
    isIndependentApp
    mkTagOverlay
    ;
}
