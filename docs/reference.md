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

Use the root input names in your flake. The following policy tries the candidate, earlier publications of its channel, validated local history, then a second input.

```toml
[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[fallback]
enable = true
order = ["primary", "cache:https://cache.nixos.org", "last_known_good", "secondary"]
```

In a module, use the same strings in `programs.nfu.fallback.order`. Each package starts at the beginning. Omitting a step disables it. The list must start with `primary` and contain no duplicates. Use `["primary"]` to require the candidate to pass the package probes. With `enable = false`, the target goes directly to full validation and Nix can build locally.

| Step | Selection rule |
| --- | --- |
| `primary` | Evaluate the candidate and query the Nix build plan. Significant local builds require permission. |
| `cache:<url>` | Try up to ten earlier publications, newest first. Require the checked output and its entire runtime closure on this HTTP(S) cache, even if already installed. Different caches can occupy different positions. |
| `build` | Try a local build of the candidate here. For example, put it after the cache and before history. |
| `last_known_good` | Probe the last approved primary revision for this target, input and attribute against the new configuration. |
| `secondary` | Probe the named secondary input when configured. |

A package policy with `allow_local_build = true` permits an immediate primary build. With an explicit order, history and secondary must pass the binary check. The legacy configuration applies the per-package permission to all three inputs. The archive always requires a binary closure. The cache URL selects a store for inspection. Nix still uses your own substituters and trust settings during validation. A publication can exist while its package or a dependency is missing. If a query is inconclusive, the transaction stops.

The channel comes from the original reference and resolved GitHub source for NixOS/nixpkgs in the candidate lock. The CLI reads the public nix-releases S3 index using curl, verifies full revisions and asks Nix for their fixed sources. It shares listing pages and pins across probes. Forks, ambiguous channels and candidates absent from the archive skip this step. Use `-v` to see policy sources, revisions, rejected attempts and listing costs. The lookup uses no Git history walk and needs no npc installation.

Apply the overlay to the same package set the target exposes, including when setting `applyOverlay = false`. The CLI checks the pinned revision on the selected package. Commit both locks. Lock format 1 accepts `source = "release"`. Upgrade both the CLI and the Nix library together. Older readers reject this source. The overlay uses the stored revision and narHash directly, so another checkout can build without the CLI, the release index or local history.

### Migrating fallback settings

Without an explicit order, the existing primary, history and optional secondary policy applies. Publication search is opt-in. Replace the legacy keys in the same configuration source together.

- Replace `prefer_secondary_over_last_known_good` with the desired list order. Omit a disabled step in place of `allow_secondary` or `allow_last_known_good`.
- Replace `prefer_binary_cache = false` with an explicit `build` position to permit a primary build after a miss.
- `remote_cache_check` and `remote_caches` verify known candidates. Keep that configuration for the previous behavior. A `cache:<url>` step searches earlier revisions after the primary fails.

Version 2 of the module specification exports only explicitly defined options. An explicit empty list or null clears an inherited value where the option permits it. With version 1 modules the CLI treats values equal to module defaults as omitted, since their origin is unavailable.

Explicit module values take priority over TOML, followed by defaults. A module list replaces the entire TOML list. Neither source can re-enable fallback or alternatives vetoed by the other source. A declared secondary input alone cannot add a step to an explicit list.

### Validation and recovery

`plan` probes the candidate in a temporary worktree and reports permitted local builds without recording approval. `update` and `retry` run configured checks and build the full target with all selected overrides before writing both locks in the working tree. A failed combined build ends the attempt. Inspect the command and complete diagnostic in `.git/nfu/last-failure.log`. Committing and activation are manual.

The per-package ledger in `.git/nfu/history.jsonl` records each validated build and the source actually used, including an earlier primary release. A secondary success preserves the preceding primary approval. Validation covers the target build, which can use cached binaries. It requires neither activation nor launching the application. When no history exists yet for the target, `update` first validates the current configuration to seed `last_known_good`. Missing history still allows archive search. Use `rollback --all` (or `rollback --input NAME`) to restore locks in the working tree without committing.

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
      order = [ "primary" "cache:https://cache.nixos.org" "last_known_good" "secondary" ];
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
order = ["primary", "last_known_good", "secondary"]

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
- `plan`, `update`, and `retry` all mirror tracked and staged local edits into the isolated worktree (matching how Nix evaluates a Git flake). `update` and `retry` write validated locks directly to the working tree and record `.git/nfu/history.jsonl` without creating commits or Git refs.
- `plan` and `update` accept repeated `--input NAME` flags. Omit them to update all inputs. Empty, flag-like (`-...`) or unmatched input names fail before writing either lock. For example, `nfu plan --input nixpkgs --input nixpkgs-stable` previews two inputs. Consecutive `nfu update --input ...` runs preserve previous uncommitted lock edits. A failure can write `.git/nfu/last-failure.log`; a subsequent successful `update` or `retry` clears it.
- `status --json` returns `lockPresent: false` when the configured lock is missing. A valid empty lock has `lockPresent: true` and `activeCount: 0`. Entries with `source = "input"` must specify a non-empty `input`. Use `plan` to evaluate the flake and its inputs.

### First update

When `.git/nfu/history.jsonl` has no record yet for the target, `update` first validates the current pre-update configuration and records it as the initial `last_known_good` baseline. If this baseline build fails, the update continues with a warning and no `last_known_good` baseline for that run. A network failure stops the update.

### Local state

`nfu` uses `.git/nfu/run.lock` to prevent concurrent writes. It stores validation history in `.git/nfu/history.jsonl` and failure diagnostics in `.git/nfu/last-failure.log`. It never creates Git commits, stages files in the repository index, or writes Git refs.

## Recovery

**`rollback` defaults to `--all` and never commits.** When either `flake.lock` or `nfu.lock` differs from `HEAD` (including staged edits or a deleted tracked lockfile), `rollback` restores the lock(s) from `HEAD` in the working tree. Review `git diff` before running it.

When both locks match `HEAD`, `rollback --all` finds the most recent commit that modified `flake.lock` or `nfu.lock` (regardless of commit message) and restores both locks to its parent (`<commit>^`) in the working tree.

`--input all` is an alias for `--all`; `--input NAME` restores a single input (and its transitive dependencies) from `HEAD` when locks are dirty, or from the parent of the most recent commit that modified `flake.lock` when locks are clean. It also restores `nfu.lock` when reverting the primary/secondary input or any input referenced by overrides.
