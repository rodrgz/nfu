# nfu reference

[Getting started](../README.md#getting-started) · [Configuration](#configuration) · [Commands](#commands) · [Recovery](#recovery)

## Initialization

The current Git flake takes precedence over `$FLAKE`. If the current directory is outside a Git flake, `nfu` uses the path in `$FLAKE`.

`nfu init` creates `nfu.toml` and an empty `nfu.lock`. It looks for input names in `flake.lock`. Check the generated names against your flake.

`init` looks for `nixosConfigurations`, `darwinConfigurations` and `homeConfigurations` in that order, expanding opaque sections reported by `nix flake show --json` via `nix eval --apply builtins.attrNames`. Without `--target` it takes the first name from the first populated section. With `--target` it searches all three sections and lists available names on a miss. When discovery succeeds, an unknown `--target` stops initialization before either file is written. If discovery fails, check the assumed `nixosConfigurations.<name>` in `nfu.toml`. The fallback name is `default`. JSON output reports the assumption in `discoveryWarning`.

For `--mode explicit`, fill `packages.include` before planning. For a custom build output, set `type = "flake-attr"` and `attr` manually. Set `pkgs_attr` to the package set used for probes, and select explicit mode.

`init --validate-baseline` builds the initial baseline if HEAD and `flake.lock` exist. If validation fails, the generated files stay on disk. **`init --force` overwrites both files.**

## Configuration

### Inputs and fallback order

Assign the roles using the input names in your flake. For example, to try `rolling`, then `release`, then the last validated revision of `rolling`, use:

```toml
[inputs]
primary = "rolling"
secondary = "release"

[fallback]
prefer_secondary_over_last_known_good = true
```

To use the same order in a Nix module, set `programs.nfu.fallback.preferSecondaryOverLastKnownGood = true;`. The primary input always comes first. `nfu` skips disabled or unavailable fallbacks.

### Overlays and multiple hosts

Because `nfu.lib.mkOverlay` is a pure overlay, it works identically for NixOS (including `home-manager.useGlobalPkgs = true`), `nix-darwin`, standalone Home Manager, and `devShells`.

For a shared flake, create an overlay for each host with its own `target`. The overlay merges global overrides with the matching target's entries. Target entries win for the same package.

In `overlays/default.nix`, use `lockFile = ../nfu.lock;` and `target = "myhost";` for the host `myhost`. When moving to multiple targets, run `nfu retry --target NAME` for each host. The first multi-target write clears the old global overrides.

Use dotted paths such as `foo.bar` for nested packages. An override replaces that leaf inside an attribute-set parent and preserves its siblings. Choose either a parent or its children in a given target. The overlay rejects overlapping paths such as `foo` and `foo.bar`, and overrides under a parent listed in the overlay’s `exclude` option.

### Nix modules

To install the CLI and declare package policy in Nix, import the module for your platform.

- `inputs.nfu.nixosModules.default`
- `inputs.nfu.homeManagerModules.default`
- `inputs.nfu.darwinModules.default`

Configure `programs.nfu` in a module at the repository root. Adjust the lock path if the module lives elsewhere.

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

### TOML settings

Place top-level keys before the first table. For example, this configuration builds the `myhost` host with `nom` when live output is enabled.

```toml
version = 1
lock_file = "nfu.lock"
build_command = ["nom", "build", "--no-link", "--no-update-lock-file", "{target}"]

[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[targets.myhost]
type = "nixos"
attr = "nixosConfigurations.myhost"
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
- With the module enabled, the exported policy can override the TOML defaults. Setting `fallback.enable = false` or `fallback.allow_secondary = false` in TOML takes precedence even when the module enables that option. Keep target definitions and lock paths in `nfu.toml`.

Omitting `secondary` in `[inputs]` or setting it to `""` disables the secondary input. `nfu init` fills it in when it finds a separate root input named `secondary`, `nixpkgs-stable`, or `stable` in `flake.lock`. A hand-written file without `packages.mode` defaults to `explicit`. To manage a nested package and probe a different attribute, replace the packages table above with this example.

```toml
[packages]
mode = "explicit"
include = ["foo.bar"]

[packages.policy."foo.bar"]
check_attr = "foo.check"
allow_local_build = true
```

## Commands

See the [command summary](../README.md#commands) for everyday use.

### Flags and automation

- Use `--target NAME` to select a host. Supply a target when more than one is configured.
- All six commands support `--json`. Successful commands write JSON to stdout. Errors go to stderr. Exit codes are `0` for success, `1` for execution errors and `2` for usage errors.
- Use `-h` or `--help` on any command and `-V` or `--version` at the top level. `plan`, `update`, `retry` and `status` support `-v` or `--verbose`.
- `plan` and `update` accept repeated `--input NAME` flags. Omit them to update all inputs. Empty, flag-like (`-...`) or unmatched input names fail before writing either lock. For example, `nfu plan --input nixpkgs --input nixpkgs-stable` previews two inputs. `plan` mirrors tracked edits. A failure can write `.git/nfu/last-failure.log`; a subsequent successful `update` or `retry` clears it.
- `update` and `retry` require a clean index. `update` also requires clean locks and validates committed sources. `retry` includes local tracked edits. Edits outside the two locks suppress automatic commits and validated ref updates.
- `update --no-commit`, `retry --no-commit` and `rollback --no-commit` can write both locks. They skip the commit and validated ref update.
- `status --json` returns `lockPresent: false` when the configured lock is missing. A valid empty lock has `lockPresent: true` and `activeCount: 0`. Entries with `source = "input"` must specify a non-empty `input`. Use `plan` to evaluate the flake and its inputs.

### First update

Without a validated build for the target, `update` first builds HEAD. If this build fails, the update can continue without a last known good revision. A network failure stops the update. With `--no-commit`, the initial baseline stays in memory for this run.

### Local state

`nfu` uses `.git/nfu/run.lock` to prevent concurrent writes. It stores validation history in `.git/nfu/history.jsonl` and failure diagnostics in `.git/nfu/last-failure.log`. Each target has a Git ref under `refs/nfu/validated/`.

## Recovery

**`rollback` defaults to `--all`.** With unstaged lock edits (including a deleted tracked `flake.lock` or `nfu.lock`) it restores both locks from HEAD and stops. Review `git diff` before running it. Otherwise it requires an eligible update commit at HEAD and can create a revert commit. Repeating the command can therefore select a different baseline.

`--input all` is an alias for `--all`; `--input NAME` also restores `nfu.lock` when reverting the primary/secondary input or any input referenced by overrides. `--to-validated` prints shell-quoted recovery commands, leaves the working tree untouched, and cannot be combined with `--no-commit`.

### Validated refs after upgrading

Simple targets such as `myhost` keep their Git ref. Targets with ambiguous characters, including underscores, use a `%` prefix followed by the hexadecimal UTF-8 bytes of the name. The CLI accepts an old ambiguous ref only when its SHA matches the latest history record for the exact target. If recovery cannot establish a match, review the locks on a clean checkout and run `nfu retry --target NAME` to validate the target again. Use `nfu rollback --target NAME --to-validated` to inspect the recovery commands.
