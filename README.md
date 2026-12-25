# nfu — Nix Flake Updater

**Transactional Nix flake updates with binary-cache checks, per-package fallbacks, and automatic override cleanup.**

Every update starts from the original package in your primary `nixpkgs` channel inside an isolated `git worktree`. If an independent application fails evaluation, misses the binary cache (when local builds are not permitted), or fails to build, `nfu` automatically tries `nixpkgs-stable` and then the last validated primary `nixpkgs` revision for that specific package. As soon as the primary package works again on a future update, `nfu` removes the override automatically.

Your running system is never activated automatically, and `nfu.lock` records exact revisions and `narHash`es so anyone cloning your repository can run a plain `nix build` or `nixos-rebuild` without installing `nfu`.

## Quick start

Run directly with `nix run`:

```bash
nix run github:rodrgz/nfu -- init
```

Or add `nfu` as a flake input:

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
  };
}
```

### Optional NixOS / Home Manager / nix-darwin module

```nix
{
  programs.nfu = {
    enable = true;
    lockFile = ./nfu.lock;

    inputs = {
      primary = "nixpkgs";
      stable = "nixpkgs-stable";
    };

    fallback = {
      enable = true;
      preferBinaryCache = true;
      allowStable = true;
      allowLastKnownGood = true;
    };

    packages = {
      mode = "explicit"; # or "auto"
      include = [
        "qutebrowser"
        "codex"
        "firefox"
      ];
    };
  };
}
```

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
2. **Per-package history**: validated builds are stored in `refs/nfu/validated/<target>` and `.git/nfu/history.jsonl`. A build that passed using `stable` never overwrites an earlier primary `nixpkgs` revision for that package.
3. **Inconclusive error protection**: network/substituter errors (even when `nix build --dry-run` exits `0` with a download warning) and local module syntax errors abort immediately and preserve all previous choices.
4. **Pure reproducibility**: `nfu.lock` uses `builtins.fetchTree` with explicit `rev` and `narHash` for historical fallbacks—no `--impure` flag and no runtime dependency on `nfu` during `nix build`.
5. **Isolated & atomic**: validation runs in a temporary `git worktree` using `--no-link` (preserving `result`), verifies base integrity (TOCTOU) before promoting, and cleans up automatically on failure or `SIGINT`/`SIGTERM`.

## License

MIT
