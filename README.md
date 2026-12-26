# nfu — Nix Flake Updater

**Transactional Nix flake updates with binary-cache checks, per-package fallbacks, and automatic override cleanup.**

Every update starts from the original package in your primary `nixpkgs` channel inside an isolated `git worktree`. If an independent application fails evaluation, misses the binary cache (when local builds are not permitted), or fails to build, `nfu` tries the last validated primary `nixpkgs` revision for that package first, then the secondary input (default `nixpkgs-stable`). As soon as the primary package works again on a future update, `nfu` removes the override automatically.

To try the secondary input before the last known good revision, set `prefer_secondary_over_last_known_good = true` under `[fallback]` in `nfu.toml` or `programs.nfu.fallback.preferSecondaryOverLastKnownGood = true;` in Nix. The primary input always comes first. Disabled or unavailable fallbacks are skipped.

Your running system is never activated automatically, and `nfu.lock` records exact revisions and `narHash`es so anyone cloning your repository can run a plain `nix build` or `nixos-rebuild` without installing `nfu`.

## Getting started inside an existing `nix-config`

### 1. Initialize `nfu` in your flake repository

From the root of your `nix-config` Git repository:

```bash
cd /path/to/nix-config
nix run github:rodrgz/nfu -- init
```

This inspects your flake (`nix flake show --json` and `flake.lock`) and creates:

- `nfu.toml` — target definition (`nixos`, `darwin`, `home-manager`, or `flake-attr`), input names (`nixpkgs`, `nixpkgs-stable`), and `packages.mode = "auto"` by default for NixOS/Darwin/Home Manager targets (works out of the box even without importing a Nix module).
- `nfu.lock` — versioned override lockfile, starting empty (`{"overrides": {}, "version": 1}`).

You can also pass flags if you have multiple hosts or prefer an explicit package list:

```bash
nix run github:rodrgz/nfu -- init --target myhost --mode explicit
```

Assign the roles using the input names in your flake. For example, to try `rolling`, then `release`, then the last validated revision of `rolling`, use:

```toml
[inputs]
primary = "rolling"
secondary = "release"

[fallback]
prefer_secondary_over_last_known_good = true
```

Swap the two names to make `release` the primary. In the Nix module, use `programs.nfu.inputs.primary` and `programs.nfu.inputs.secondary`. Replace the former `stable` and `allow_stable` settings with `secondary` and `allow_secondary` (Nix: `allowSecondary`).

### 2. Wire `nfu` into `flake.nix`

Add `nfu` to `inputs` and apply `nfu.lib.mkOverlay` to your `nixpkgs` overlays:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nixpkgs-stable.url = "github:NixOS/nixpkgs/nixos-26.11";
    nfu = {
      url = "github:rodrgz/nfu";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, nfu, ... }@inputs: {
    overlays.nfu = nfu.lib.mkOverlay {
      inherit inputs;
      lockFile = ./nfu.lock;
    };

    # Pass outputs.overlays.nfu into your NixOS / Darwin / Home Manager pkgs overlays.
  };
}
```

Because `nfu.lib.mkOverlay` is a pure overlay, it works identically for NixOS (including `home-manager.useGlobalPkgs = true`), `nix-darwin`, standalone Home Manager, and `devShells`.

### 3. (Optional) Declare policy with the NixOS, Home Manager, or nix-darwin module

If you want `nfu` installed in your `PATH` and your fallback policy declared in Nix instead of `nfu.toml`, import one of:

- `inputs.nfu.nixosModules.default`
- `inputs.nfu.homeManagerModules.default`
- `inputs.nfu.darwinModules.default`

Then configure `programs.nfu`:

```nix
{
  programs.nfu = {
    enable = true;
    lockFile = ./nfu.lock;

    # Optional: custom build command used with -v/--verbose (shorthand string or argv list with "{target}")
    # buildCommand = [ "nom" "build" "--no-link" "--no-update-lock-file" "{target}" ];

    inputs = {
      primary = "nixpkgs";
      secondary = "nixpkgs-stable";
    };

    fallback = {
      enable = true;
      preferBinaryCache = true;
      preferSecondaryOverLastKnownGood = false;
      allowSecondary = true;
      allowLastKnownGood = true;
      # Optional: require transitive closure on remote caches (defaults to Nix's configured substituters)
      # remoteCacheCheck = true;
      # remoteCaches = [ "https://cache.nixos.org" "https://your-cache.cachix.org" ];
    };

    # Option A: explicit package list
    packages = {
      mode = "explicit";
      include = [
        "qutebrowser"
        "codex"
        "firefox"
      ];
    };

    # Option B: automatic discovery of independent user apps
    # packages = {
    #   mode = "auto";
    #   exclude = [ "niri" "waybar" "fish" ]; # optional host/session exclusions
    # };
  };
}
```

### 4. Track the new files, lock the `nfu` input, and commit

Git flakes ignore untracked files, so stage `nfu.toml` and `nfu.lock` before locking and testing:

```bash
git add nfu.toml nfu.lock
nix flake update nfu
nix flake check
git add flake.nix flake.lock
git commit -m "feat(flake): integrate nfu transactional updater"
```

### 5. Run your first update

Before installing `nfu` into your active system profile, you can invoke it directly via `nix run`:

```bash
# Inspect current state
nix run github:rodrgz/nfu -- status

# Preview what an update would change (read-only, no files or refs modified)
nix run github:rodrgz/nfu -- plan

# Run a transactional update (on the first run, confirms HEAD as the initial baseline)
nix run github:rodrgz/nfu -- update

# Or validate a flake.lock that was already updated externally (without fetching new inputs)
nix run github:rodrgz/nfu -- retry
```

Once a build passes and you want to activate the new configuration (including placing `nfu` on your `PATH` if you enabled `programs.nfu`), run your usual activation command explicitly:

```bash
sudo nixos-rebuild switch --flake .#myhost
# or: home-manager switch --flake .#user@host
```

Afterwards, run `nfu status`, `nfu plan`, `nfu update`, `nfu retry`, and `nfu rollback` directly.

## What lives in your repository

```text
nix-config/
├── flake.nix      # declares inputs.nfu and applies nfu.lib.mkOverlay
├── flake.lock     # standard Nix flake lock
├── nfu.toml       # target and default input configuration
├── nfu.lock       # active per-package overrides (versioned with flake.lock)
└── .git/nfu/      # local-only history ledger (history.jsonl) and failure logs
```

Anyone cloning `nix-config` can run a standard `nix build` or `nixos-rebuild` directly—`nfu` is not required to evaluate or build an existing `nfu.lock`.

## Commands

| Command | Purpose |
| --- | --- |
| `nfu init` | Scaffold `nfu.toml` and `nfu.lock`, and print the flake integration snippet |
| `nfu plan` | Dry-run candidate update and fallback resolution in an isolated worktree (read-only) |
| `nfu update` | Transactionally update inputs, reevaluate all overrides, validate (`nix flake check` + build `--no-link`), and promote atomically |
| `nfu retry` | Reevaluate and validate the existing `flake.lock` without fetching new revisions |
| `nfu status` | Show last validated build, active overrides, and any recent failure diagnostic |
| `nfu rollback` | Revert `flake.lock` + `nfu.lock` together (`--all`), revert one input (`--input <name>`), or print safe recovery for the last validated commit (`--to-validated`) |

## Guarantees

1. **Zero-trust reevaluation**: `nfu.lock` overrides are rebuilt from scratch on every run; past failures never renew an override.
2. **Per-package history**: validated builds are stored in `refs/nfu/validated/<target>` and `.git/nfu/history.jsonl`. History is scoped to the target, primary input name, and package. A build that passed using the secondary input never overwrites an earlier primary `nixpkgs` revision for that package.
3. **Inconclusive error protection**: network/substituter errors (even when `nix build --dry-run` exits `0` with a download warning) and local module syntax errors abort immediately and preserve all previous choices.
4. **Pure reproducibility**: `nfu.lock` uses `builtins.fetchTree` with explicit `rev` and `narHash` for historical fallbacks—no `--impure` flag and no runtime dependency on `nfu` during `nix build`.
5. **Isolated & atomic**: validation runs in a temporary `git worktree` using `--no-link` (preserving `result`), verifies base integrity (TOCTOU) before promoting, and cleans up automatically on failure or `SIGINT`/`SIGTERM`.

## License

MIT
