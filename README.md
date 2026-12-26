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

The current Git flake takes precedence over `$FLAKE`. If the current directory is outside a Git flake, `nfu` uses the path in `$FLAKE`.

The command inspects your flake (`nix flake show --json` and `flake.lock`) and creates:

- `nfu.toml` — target definition (`nixos`, `darwin`, `home-manager`, or `flake-attr`), input names (`nixpkgs`, `nixpkgs-stable`), and `packages.mode = "auto"` by default for NixOS/Darwin/Home Manager targets (works out of the box even without importing a Nix module).
- `nfu.lock` — versioned override lockfile, starting empty (`{"overrides": {}, "version": 1}`).

You can also pass flags if you have multiple hosts or prefer an explicit package list:

```bash
nix run github:rodrgz/nfu -- init --target myhost --mode explicit
```

`init` looks for `nixosConfigurations`, `darwinConfigurations` and `homeConfigurations` in that order, expanding opaque sections reported by `nix flake show --json` via `nix eval --apply builtins.attrNames`. Without `--target` it takes the first name from the first populated section. With `--target` it searches all three sections and lists available names on a miss. When discovery succeeds, an unknown `--target` stops initialization before either file is written. If discovery fails, check the assumed `nixosConfigurations.<name>` in `nfu.toml`. The fallback name is `default`. JSON output reports the assumption in `discoveryWarning`.

For `--mode explicit`, fill `packages.include` before planning. For a custom build output, set `type = "flake-attr"` and `attr` manually. Set `pkgs_attr` to the package set used for probes, and select explicit mode.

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
      target = "myhost"; # match the name in [targets.myhost]
    };

    # Pass outputs.overlays.nfu into your NixOS / Darwin / Home Manager pkgs overlays.
  };
}
```

Because `nfu.lib.mkOverlay` is a pure overlay, it works identically for NixOS (including `home-manager.useGlobalPkgs = true`), `nix-darwin`, standalone Home Manager, and `devShells`.

For a shared flake, create an overlay for each host with its own `target`. The overlay merges global overrides with the matching target's entries. Target entries win for the same package.

For example, a manual overlay for `lambda` in `overlays/default.nix` uses `lockFile = ../nfu.lock;` and `target = "lambda";`. When moving to multiple targets, run `nfu retry --target NAME` for each host. The first multi-target write clears the old global overrides.

Use dotted paths such as `foo.bar` for nested packages. An override replaces that leaf inside an attribute-set parent and preserves its siblings. Choose either a parent or its children in a given target. The overlay rejects overlapping paths such as `foo` and `foo.bar`, and excludes nested children when a parent path is listed in `exclude`.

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
    target = "myhost";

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

#### TOML settings

Place top-level keys before the first table. For example, this configuration builds the `lambda` host with `nom` when live output is enabled.

```toml
version = 1
lock_file = "nfu.lock"
build_command = ["nom", "build", "--no-link", "--no-update-lock-file", "{target}"]

[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
checks = true

[fallback]
enable = true
prefer_binary_cache = true
prefer_secondary_over_last_known_good = false
allow_secondary = true
allow_last_known_good = true
remote_cache_check = false
remote_caches = []

[packages]
mode = "auto"
exclude = []
```

- `lock_file` defaults to `nfu.lock`. Use a repository-relative file path such as `locks/nfu.lock`. Set the overlay's `lockFile` to the same file. Absolute paths, parent traversal, symlinks (including a symlinked `nfu.toml`), Git pathspecs, `.git` and reserved files (`flake.nix`, `flake.lock`, `nfu.toml`) are rejected. Newly created files honor the process `umask`.
- `inputs.primary` must be non-empty and present in `flake.lock`. It is validated before package discovery and builds.
- `build_command` accepts an executable shorthand or an argument list. `{target}` expands to the build installable. It applies to streamed builds with `-v`. `--json` disables streaming and uses the standard build command.
- `checks` defaults to `true`. Set it to `false` under a target to skip `nix flake check` for that target. The final build still runs.
- `packages.include` adds package names. `packages.exclude` filters auto discovery. A `[packages.policy."foo.bar"]` table can set `allow_local_build` and `check_attr`. Unknown keys fail parsing. Check the reported table and key when upgrading.
- With the module enabled, the exported policy can override the TOML defaults. Keep target definitions and lock paths in `nfu.toml`.

Set `secondary = ""` in `[inputs]` to disable the secondary input. Its default is `nixpkgs-stable`. A hand-written file without `packages.mode` defaults to `explicit`. To manage a nested package and probe a different attribute, replace the packages table above with this example.

```toml
[packages]
mode = "explicit"
include = ["foo.bar"]

[packages.policy."foo.bar"]
check_attr = "foo.check"
allow_local_build = true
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

# Preview the candidate in a temporary worktree. A failure can save a diagnostic log.
nix run github:rodrgz/nfu -- plan

# Update inputs. An ordinary baseline build failure allows the first update to
# continue without a last-known-good revision. Network errors abort the update.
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
| `nfu plan` | Preview input changes and package fallbacks in an isolated worktree |
| `nfu update` | Transactionally update inputs, reevaluate all overrides, run configured checks, build with `--no-link` and promote the lock pair |
| `nfu retry` | Reevaluate and validate the existing `flake.lock` without fetching new revisions |
| `nfu status` | Show last validated build, active overrides, and any recent failure diagnostic |
| `nfu rollback` | Revert `flake.lock` + `nfu.lock` together (`--all`), revert one input (`--input <name>`), or print safe recovery for the last validated commit (`--to-validated`) |

### Flags and automation

- Use `--target NAME` to select a host. Supply a target when more than one is configured.
- All six commands support `--json`. Successful commands write JSON to stdout. Errors go to stderr. Exit codes are `0` for success, `1` for execution errors and `2` for usage errors.
- Use `-h` or `--help` on any command and `-V` or `--version` at the top level. `plan`, `update`, `retry` and `status` support `-v` or `--verbose`.
- `init` acquires `.git/nfu/run.lock` to prevent concurrent writes. `init --validate-baseline` builds the initial baseline if HEAD and `flake.lock` exist; if baseline validation fails, the generated `nfu.toml` and `nfu.lock` remain on disk. `init --force` overwrites both generated files.
- `plan` and `update` accept repeated `--input NAME` flags. Omit them to update all inputs. Empty, flag-like (`-...`) or unmatched input names fail before promotion. For example, `nfu plan --input nixpkgs --input nixpkgs-stable` previews two inputs. `plan` mirrors tracked edits. A failure can write `.git/nfu/last-failure.log`; a subsequent successful `update` or `retry` clears it.
- `update` and `retry` require a clean index. `update` also requires clean locks and validates committed sources. `retry` includes local tracked edits. Edits outside the two locks suppress automatic commits and validated ref updates.
- `update --no-commit`, `retry --no-commit` and `rollback --no-commit` can write both locks. They skip the commit and validated ref update.
- `status --json` returns `lockPresent: false` when the configured lock is missing. A valid empty lock has `lockPresent: true` and `activeCount: 0`. Entries with `source = "input"` must specify a non-empty `input`. Use `plan` to evaluate the flake and its inputs.
- **`rollback` defaults to `--all`.** With unstaged lock edits (including a deleted tracked `flake.lock` or `nfu.lock`) it restores both locks from HEAD and stops. Review `git diff` before running it. Otherwise it requires an eligible update commit at HEAD and can create a revert commit. Repeating the command can therefore select a different baseline. `--input all` is an alias for `--all`; `--input NAME` also restores `nfu.lock` when reverting the primary/secondary input or any input referenced by overrides. `--to-validated` prints shell-quoted recovery commands, leaves the working tree untouched, and cannot be combined with `--no-commit`.

### Validated refs after upgrading

Simple targets such as `lambda` keep their Git ref. Targets with ambiguous characters, including underscores, use a `%` prefix followed by the hexadecimal UTF-8 bytes of the name. The CLI accepts an old ambiguous ref only when its SHA matches the latest history record for the exact target. If recovery cannot establish a match, review the locks on a clean checkout and run `nfu retry --target NAME` to validate the target again. Use `nfu rollback --target NAME --to-validated` to inspect the recovery commands.

## Guarantees

1. **Zero-trust reevaluation**: `nfu.lock` overrides are rebuilt from scratch on every run; past failures never renew an override.
2. **Per-package history**: validated builds are stored in `refs/nfu/validated/<target>` and `.git/nfu/history.jsonl`. History is scoped to the target, primary input name, and package. A build that passed using the secondary input never overwrites an earlier primary `nixpkgs` revision for that package.
3. **Inconclusive error protection**: network/substituter errors (even when `nix build --dry-run` exits `0` with a download warning) and local module syntax errors abort immediately and preserve all previous choices.
4. **Pure reproducibility**: `nfu.lock` uses `builtins.fetchTree` with explicit `rev` and `narHash` for historical fallbacks—no `--impure` flag and no runtime dependency on `nfu` during `nix build`.
5. **Isolated validation and paired writes**: validation runs in a temporary Git worktree. The default build uses `--no-link` to preserve `result`. Before promotion, `nfu` rechecks HEAD, the index and both lockfiles. If the second write fails, it attempts to restore the first lock and reports any restoration failure. Validation cleans up the temporary worktree on completion, failure, `SIGINT` and `SIGTERM`.

## License

MIT
