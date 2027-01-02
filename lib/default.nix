{
  hosts = import ./hosts.nix;
  inherit (import ./overlays.nix) mkOverlay;
  inherit (import ./lock.nix { }) readLock;
}
