# nfu reference

[Getting started](../README.md#getting-started) · [Configuration](#configuration) · [Commands](#commands) · [Recovery](#recovery)

## Initialization

The current Git flake takes precedence over `$FLAKE`. If the current directory is outside a Git flake, `nfu` uses the path in `$FLAKE`.

`nfu init` creates `nfu.toml` and an empty `nfu.lock`. It looks for input names in `flake.lock`. Check the generated names against your flake.

For NixOS, nix-darwin and standalone Home Manager flakes, `init` looks for `nixosConfigurations`, `darwinConfigurations` and `homeConfigurations` in that order, expanding opaque sections reported by `nix flake show --json` via `nix eval --apply builtins.attrNames`. Without `--target` it takes the first name from the first populated section. With `--target` it searches all three sections and lists available names on a miss. When discovery succeeds, an unknown `--target` stops initialization before either file is written. If discovery fails, check the assumed `nixosConfigurations.<name>` in `nfu.toml`. The fallback name is `default`. JSON output reports the assumption in `discoveryWarning`.

For standalone application flakes or custom outputs, pass `--attr ATTR`:

```bash
nfu init --attr packages.x86_64-linux.default
```

- `--target NAME` defaults to `default` and sets `type = "flake-attr"` with the supplied `attr`.
- Without `--pkgs-attr`, `packages.mode` is `"explicit"` with `include = []`, so `nfu update` and `nfu build` work without package probing.
- Pass `--pkgs-attr ATTR` alongside `--attr` to configure a package root for explicit per-package fallback management. Passing `--pkgs-attr` without `--attr`, or combining `--attr` with `--mode auto`, exits `2`.

For `--mode explicit` on system targets, fill `packages.include` before running `nfu update`.

`init --validate-baseline` builds the initial baseline if `HEAD` and `flake.lock` exist. If validation fails, the generated files stay on disk. **`init --force` overwrites both files.**

## Standalone application flakes

A standalone Git flake without `nixosConfigurations`, `darwinConfigurations` or `homeConfigurations` outputs works directly with `nfu init --attr`, `nfu update` and `nfu build` (see [the minimal example](../examples/minimal/flake.nix)):

```bash
nfu init --attr packages.x86_64-linux.default
git add nfu.toml nfu.lock
nfu update
git diff
nfu build
```

When you also want `nfu` to manage per-package fallbacks in a standalone flake, pass `--pkgs-attr packages.x86_64-linux`, apply `nfu.lib.mkOverlay` when importing `nixpkgs`, and list package names under `packages.include` in `nfu.toml`.

### Hybrid flakes and channel entry points

`nfu` operates on Git flakes and the `(flake.lock, nfu.lock)` pair rather than channel profiles (`nix-channel`). For projects that still expose a legacy `default.nix` alongside `flake.nix`, share the expression by having `default.nix` accept `pkgs` with a channel fallback while `flake.nix` passes the overlayed `pkgs`:

```nix
# default.nix
{
  pkgs ? import <nixpkgs> { },
}:
pkgs.hello
```

```nix
# flake.nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nfu = {
      url = "github:rodrgz/nfu";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, nfu, ... }@inputs:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [
          (nfu.lib.mkOverlay {
            inherit inputs;
            lockFile = ./nfu.lock;
          })
        ];
      };
    in
    {
      packages.${system}.default = import ./default.nix { inherit pkgs; };
    };
}
```

Legacy callers running `nix-build` continue to evaluate `default.nix` against `<nixpkgs>`, while flake callers use `nfu update`, `git diff`, and `nfu build` against the pinned lock pair.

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
| `cache:<url>` | Try up to ten earlier publications, newest first. First check that your local Nix build plan requires no local builds using your configured substituters; otherwise the publication is rejected and querying `<url>` is skipped (`-v` reports this with credentials redacted). Then require the checked output and its entire runtime closure on `<url>`, even if already installed. Different caches can occupy different positions. |
| `build` | Try a local build of the candidate here. For example, put it after the cache and before history. |
| `last_known_good` | Probe the last approved primary revision for this target, input and attribute against the new configuration. |
| `secondary` | Probe the named secondary input when configured. |

A package policy with `allow_local_build = true` permits a deferred local build on `primary` during preparation (`update` reports it as pending build validation and includes it in `plannedLocalBuilds`). Earlier archive, `last_known_good`, and `secondary` attempts still require a binary cache hit. A `cache:<url>` step enforces both requirements in order: (1) the local Nix plan must dispense with local builds using your configured substituters and trust settings (otherwise the remote query to `<url>` is skipped and `-v` explains why without leaking URL credentials or query parameters), and (2) `<url>` must contain the output and its entire runtime closure (a conclusive miss moves to the next candidate; an inconclusive query stops the transaction).

The channel comes from the original reference and resolved GitHub source for NixOS/nixpkgs in the candidate lock. The CLI reads the public nix-releases S3 index using curl, verifies full revisions and asks Nix for their fixed sources. It shares listing pages and pins across probes. Forks, ambiguous channels and candidates absent from the archive skip this step. Use `-v` to see policy sources, revisions, rejected attempts and listing costs. The lookup uses no Git history walk and needs no npc installation.

Apply the overlay to the same package set the target exposes, including when setting `applyOverlay = false`. The CLI checks the pinned revision on the selected package. Commit both locks. The overlay uses the stored `rev`/`narHash` directly, so another checkout can build without the CLI, the release index or local history.

`nfu.lock` v1 uses a strict closed schema: `version` must be the JSON integer `1` (floats such as `1.0` are rejected), `"input"` sources require at least one character outside the Unicode `White_Space` set (preserving valid names verbatim), and unknown keys (including `null` values) are rejected at every level across all targets (including inactive targets) by both the CLI and `nfu.lib.readLock`:

| Object | Allowed keys |
| --- | --- |
| Root | `version`, `overrides`, `targets` |
| `targets.<target>` | `overrides` |
| Every override | `source`, `reason`, `detail`, `candidateNixpkgsRev`, plus the variant keys below |
| `source = "input"` | `input` |
| `source = "release"` | `locked` |
| `source = "last-known-good"` | `locked`, `approvedCommit` |
| `locked` | `type`, `owner`, `repo`, `rev`, `narHash`, `url`, `host`, `dir`, `ref`, `path` |

When `order` is omitted, the default order is `["primary", "last_known_good", "secondary"]` if `inputs.secondary` is configured, and `["primary", "last_known_good"]` when `inputs.secondary` is omitted or null. Unknown keys in `[fallback]` fail configuration parsing.

The module specification exports only explicitly defined options (`version = 1`). An explicit empty list or null clears an inherited value where the option permits it.

Explicit module values take priority over TOML, followed by defaults. A module list replaces the entire TOML list. Neither source can re-enable `fallback.enable` if the other source sets it to `false`. A declared secondary input alone cannot add a step to an explicit list.

### Validation, receipts, and NixOS workflow

The recommended workflow runs two stages with manual review in between:

```bash
nfu update
git diff
nfu build
```

Optional preparation paths:

- `nfu update --dry-run` evaluates the candidate in an isolated worktree, leaves both checkout locks untouched, and stores a checkout-local preview in `<git-dir>/nfu/preview.json`. A matching subsequent `nfu update` reuses and consumes that exact candidate without re-querying upstream or binary caches.
- `nfu update --locked` keeps `flake.lock` byte-for-byte unchanged and recalculates per-package fallbacks against the current pins (for example, after recovering a primary package or running `nix flake lock` for a newly added input).

**Stage 1 (`nfu update`)** queries metadata and binary caches. It uses the Nix setting `allow-import-from-derivation`, which defaults to `true`. When evaluation reads a derivation output, Nix may fetch or build it, even during `--dry-run`. The package policy governs the build plan. It does not restrict these evaluation dependencies. The update skips `nix flake check` and target validation. It writes the candidate `flake.lock` and `nfu.lock` without mutating `.git/nfu/history.jsonl`.

**Stage 2 (`nfu build`)** never invokes input refreshes, release archive lookups, or fallback selection. It mirrors the checkout's exact lock pair and tracked/staged source into an isolated worktree, verifies binary-only selections (with substitute-only realization where required), realizes explicitly managed packages outside the target closure, runs `nix flake check` when `checks = true`, and realizes the target installable. On success, `nfu build` optionally publishes `--out-link PATH` and appends a receipt to `.git/nfu/history.jsonl` identifying the `target`, `installable`, and exact BLAKE3 digests (`flakeLockBlake3`, `nfuLockBlake3`) of both lockfiles. A failed step leaves both checkout locks untouched and writes the complete diagnostic to `.git/nfu/last-failure.log`; a subsequent successful `nfu build` clears it.

The per-package ledger in `.git/nfu/history.jsonl` records each validated build and the source actually used, including an earlier primary release. A secondary success preserves the preceding primary approval for `last_known_good`. Validation requires neither system activation nor launching the application.

#### NixOS and native command comparison

| Step | Native Nix / NixOS | With `nfu` |
| --- | --- | --- |
| Refresh input pins | `nix flake update` (pins only) | `nfu update` (refreshes pins + resolves per-package overrides) |
| Fill missing pins keeping existing pins | `nix flake lock` | `nix flake lock` followed by `nfu update --locked` |
| Review changes | `git diff` | `git diff` |
| Build & output link | `nixos-rebuild build --flake .#myhost` | `nfu build --out-link result` (enforces policy, checks, and records local validation receipt) |
| Activate system | `sudo nixos-rebuild switch --flake .#myhost` | `sudo nixos-rebuild switch --flake .#myhost` (always manual) |

### Overlays and multiple hosts

Because `nfu.lib.mkOverlay` is a pure overlay, it works identically for NixOS (including `home-manager.useGlobalPkgs = true`), `nix-darwin`, standalone Home Manager, and `devShells`.

For a shared flake, create an overlay for each host with its own `target`. The overlay merges global overrides with the matching target's entries. Target entries win for the same package.

In `overlays/default.nix`, use `lockFile = ../nfu.lock;` and `target = "myhost";` for the host `myhost`. When moving to multiple targets, run `nfu update --locked --target NAME` and `nfu build --target NAME` for each host. The first multi-target write clears the old global overrides.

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
        "chromium"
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
- `packages.include` adds package names. `packages.exclude` filters automatic discovery. `packages.mode = "auto"` discovers Home Manager user applications (standalone Home Manager or NixOS/nix-darwin with `home-manager.useGlobalPkgs = true`); hosts without Home Manager should use `mode = "explicit"` with `packages.include`. A `[packages.policy."foo.bar"]` table can set `allow_local_build` and `check_attr`. Unknown keys fail parsing. Check the reported table and key when upgrading.
- With the module enabled, the exported policy can override the TOML defaults. Setting `fallback.enable = false` in TOML takes precedence even when the module enables that option. Keep target definitions and lock paths in `nfu.toml`.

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

See the [command summary](../README.md#commands) for everyday use. The former `plan` and `retry` subcommands have been replaced by `nfu update --dry-run`, `nfu update --locked`, and `nfu build`; invoking either retired subcommand exits `2`.

### Flags and automation

- Use `--target NAME` with init, update, build and status to select a target. Rollback applies to all targets. Supply a target when more than one is configured; a sole target is selected automatically.
- All five commands (`init`, `update`, `build`, `status`, `rollback`) support `--json`. Successful commands emit one JSON object on stdout. Errors go to stderr.
- Process exit codes:
  - `0`: success (`init`, `update` preview/prepared, `build` validated, `status`, `rollback`)
  - `1`: execution, evaluation, build, lock, output, or storage error
  - `2`: CLI usage or argument validation error (including unknown flags, retired subcommands, `--locked` with `--input`, `--mode auto` with `--attr`, or `--pkgs-attr` without `--attr`)
- Use `-h` or `--help` on any command and `-V` or `--version` at the top level. Global `-v` or `--verbose` works before or after any subcommand: it exposes update timings, fallback decisions, and full override details, streams build output via Tee (`build_command` when configured), and shows status override details.
- Once a subprocess exits, `nfu` gives its stdout and stderr up to five seconds to reach EOF. If a stream stays open past that deadline, `nfu` stops the subprocess group and reports which streams were pending. Builds and evaluations can run for as long as their direct subprocess is alive. Descendants that leave the subprocess group can outlive it. Close or redirect both output streams before starting any detached work.
- `update` and `build` both mirror tracked and staged local edits into the isolated worktree (matching how Nix evaluates a Git flake) without creating commits, staging files, or writing Git refs.
- `update` accepts repeated `--input NAME` flags (or `--locked` to preserve pins; `--locked` conflicts with `--input`). Empty, flag-like (`-...`) or unmatched input names fail before writing either lock. Consecutive `nfu update --input ...` runs preserve previous uncommitted lock edits.
- `build` defaults to emitting store paths (`outPaths`) with `outLinks: []` and leaves any existing checkout `result` symlink untouched. Pass `--out-link PATH` (relative paths resolve from the checkout root) to create Nix output links (`result` for the default output, `result-<output>` for additional outputs; a regular file at the destination exits `1` without overwriting it).
- `status --json` reports `lockPresent`, `lockPairStatus` (`"missing"`, `"pending"`, or `"validated"`), `lastSuccessfulBuild`, `overrides`, `activeCount`, and `lastFailureLog`. Each valid status state (`missing`, `pending`, `validated`) exits `0`; unreadable or invalid lock/history data exits `1`.

### Local state

`nfu` uses `.git/nfu/run.lock` to prevent concurrent writes. It stores checkout-local dry-run previews in `<checkout-git-dir>/nfu/preview.json`, checkout-local update fast-path metadata in `<checkout-git-dir>/nfu/last-update.json` (bypassed by `nfu update --locked` and `nfu update --dry-run`; when inputs, tracked source, configuration, and Nix settings are unchanged, healthy primary packages skip re-probing while active fallbacks are always revalidated against their caches — run `nfu update --locked` to re-probe all packages from scratch), shared release archive cache entries in `.git/nfu/release-cache.json`, validation history in `.git/nfu/history.jsonl`, and failure diagnostics in `.git/nfu/last-failure.log`. It never creates Git commits, stages files in the repository index, or writes Git refs.

## Recovery

**`rollback` defaults to `--all` and never commits.** When either `flake.lock` or `nfu.lock` differs from `HEAD` (including staged edits or a deleted tracked lockfile), `rollback` restores the lock(s) from `HEAD` in the working tree. Review `git diff` before running it.

When both locks match `HEAD`, `rollback --all` finds the most recent commit that modified `flake.lock` or `nfu.lock` (regardless of commit message) and restores both locks to its parent (`<commit>^`) in the working tree.

`--input all` is an alias for `--all`; `--input NAME` restores a single input (and its transitive dependencies) from `HEAD` when locks are dirty, or from the parent of the most recent commit that modified `flake.lock` when locks are clean. It also restores `nfu.lock` when reverting the primary/secondary input or any input referenced by overrides. A release or last-known-good pin in either lock also triggers restoration of the override lock because its input can depend on module policy. Rollback runs offline.
