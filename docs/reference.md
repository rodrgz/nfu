# nfu reference

[Getting started](../README.md#getting-started) · [Tutorial](tutorial.md)

- [Commands](#commands) and [automation](#flags-and-automation)
- [Configuration](#configuration), [packages](#managed-packages), and
  [fallback order](#inputs-and-fallback-order)
- [Nix modules](#nix-modules), [multiple hosts](#overlays-and-multiple-hosts),
  and [standalone flakes](#standalone-application-flakes)
- [Validation and NixOS workflow](#validation-receipts-and-nixos-workflow),
  [local state](#local-state), and [lock format](#override-lock-format)
- [Troubleshooting and rollback](#recovery)

`nfu` needs Git and Nix 2.34.9 or later with `nix-command` and `flakes`
enabled. CI tests it with Nix 2.34.9 and 2.36.1 on x86-64 Linux, and runs the
test suite, without a real Nix, on macOS.

## Commands

Run `nfu` inside a Git repository with `flake.nix` at the root. From outside
a Git flake, set `FLAKE` to the repository path. The current Git flake takes
precedence over `FLAKE`, and an empty `FLAKE` counts as unset.

When no repository can be used, the error says why: `git` is missing, Git
refuses a repository owned by another user (with its `safe.directory` advice),
the repository has no `flake.nix`, there is no repository, or `FLAKE` names a
directory that can't be used.

| Command | Effect |
| --- | --- |
| [`nfu init`](#initialization) | Create the configuration and initial override lock. |
| [`nfu update`](#updates) | Prepare input pins and package overrides for review. |
| [`nfu build`](#builds) | Build the current lock pair and record success locally. |
| [`nfu status`](#status) | Inspect the lock pair, active overrides, and recent failures. |
| [`nfu rollback`](#recovery) | Restore locks in the working tree from Git history. |

`update` resolves every target in `nfu.toml`, or one with `--target NAME`.
`build` and `status` work on one target: pass `--target NAME` when there are
several. [Rollback](#recovery) affects the shared lockfiles.

### Initialization

```bash
nfu init --target myhost --mode explicit
```

`init` writes `nfu.toml`, creates an empty `nfu.lock` if missing, and prints
the next steps. Check the [inputs](#inputs-and-fallback-order) and target before
committing. The `order` it writes also tries
[earlier releases](#earlier-releases-and-binary-caches) from
`https://cache.nixos.org`, before local history.

If `nfu.toml` already exists, `init` stops. **`--force` overwrites both
files**, including any existing overrides.

For system and Home Manager flakes, `init` looks for targets in
`nixosConfigurations`, `darwinConfigurations`, then `homeConfigurations`.
It uses `nix flake show --json` and queries attribute names with `nix eval`
for opaque sections.

- With `--target NAME`, it searches all three sections. If discovery succeeds
  but the name is missing, it lists available names and writes neither file.
- Without `--target`, it selects the first name in the first populated section.
- If discovery fails, check the warning and the assumed
  `nixosConfigurations.<name>` in `nfu.toml`. The fallback name is `default`.
  JSON output includes `discoveryWarning`.

The default mode for these targets is `auto`. Use `--mode explicit` to
[choose packages yourself](#managed-packages). For a custom flake output,
use [`--attr`](#standalone-application-flakes).

With `--validate-baseline`, `init` runs a build after writing the files if
both `HEAD` and `flake.lock` exist, and shows the progress that `nfu build`
shows. A failed build leaves the files in place.
To record a baseline for an explicit package list, fill in `packages.include`
and run `nfu build` after integrating the overlay.

### Updates

```bash
nfu update
git diff HEAD -- flake.lock nfu.lock
nfu build
```

By default, `nfu update` refreshes all inputs, checks managed packages, and
writes the proposed lock pair to the working tree. It can create the first
`flake.lock`. Stage any new lockfiles before reviewing them with
`git diff HEAD`.

| Option | Effect |
| --- | --- |
| `--target NAME` | Recalculate the overrides of this target alone. |
| `--input NAME` | Refresh just this input. Repeat for multiple inputs. |
| `--locked` | Keep `flake.lock` byte for byte and recalculate overrides. Requires an existing `flake.lock`. |
| `--dry-run` | Save a local preview. Leave both checkout locks untouched. Combine with either option above. |
| `-v` | Show timings, policy sources, candidate revisions, and reasons for rejected attempts. |

You can run successive updates for different inputs without losing earlier
uncommitted lock changes. Empty, flag-like, and unmatched input names fail
before either lock changes. `--locked` conflicts with `--input`.

`update` also fails when Nix can't write `flake.lock` because an input has
uncommitted changes, such as a local `git+file` input. Commit them there, or
refresh the other inputs with `--input`. The second way needs a `flake.lock`
that already has that input.

Without `--target`, `update` refreshes the inputs once, resolves every target
against that `flake.lock`, and writes one pair of locks. If any target fails,
nothing is written and the error names the target. Entries of targets that
`nfu.toml` no longer defines are dropped from `nfu.lock`.

With `--target`, the other entries stay as they are. When `flake.lock`
changes, a note lists the targets that weren't rechecked: their overrides were
chosen for the previous pins.

#### Previews

Use `nfu update --dry-run` to preview all inputs, or select one as shown
below. Repeat the command without `--dry-run` to apply the saved candidate.

```bash
nfu update --input nixpkgs --dry-run
nfu update --input nixpkgs
```

Reuse requires the same `--target` choice, input selection, refresh mode, `HEAD`, lock
contents, tracked source, configuration, history, and Nix settings. A match
skips upstream and cache queries. A mismatch triggers fresh preparation.
A successful update consumes or replaces the preview. Run another dry run
to request a fresh preview.

**Evaluation can fetch or build dependencies, even during a dry run.**
For example, import from derivation (IFD) lets evaluation read a build
output when Nix allows it. Package policies govern the build plan for
managed packages. Evaluation dependencies and the rest of the system can
still require local builds.

#### Reading the report

| Label | What changed for this package |
| --- | --- |
| `[opened]` | It switched from the primary input to a fallback. |
| `[kept]` | It kept the same override. |
| `[switched]` | It moved to a different fallback. |
| `[removed]` | The override is gone. Check the reason for recovery, a pending local build, or a policy change. |

`Pending build validation` lists primary packages that need a permitted
local build. Preparation defers those builds to `nfu build`.

### Builds

`nfu build` requires both locks. It checks that the pins match the declared
inputs and verifies that the target uses the selected overrides. It enforces
binary-only selections again and builds explicitly managed packages even
if the target doesn't depend on them. It then runs `nix flake check` unless
`checks = false` and builds the target. The exit status of that build decides
whether it succeeded, whatever it warned about on the way.

A build uses the exact pair on disk. It never refreshes inputs, searches the
release archive, or selects a different fallback. If it fails, the locks stay
in place for inspection. See [recovery](#recovery).

By default, the command prints store paths and leaves any existing `result`
link alone. Pass `--out-link PATH` to publish output links. Relative paths
start at the repository root. For example, `--out-link result` creates
`result` for the default output and `result-<output>` for additional outputs.
A regular file at the destination causes an error and stays intact.

### Status

`nfu status` shows the target, lock pair, last successful build, active
overrides, and the last failure log if available. Use `-v` for override
details.

| `lockPairStatus` | Meaning |
| --- | --- |
| `missing` | At least one lockfile is absent. |
| `pending` | Both files exist, but local history has no matching build of this target. |
| `source-changed` | The target was built with these pins and overrides, and a tracked file changed since. |
| `validated` | Local history records a successful build of this target and installable with these pins, overrides and tracked files. |

A build is matched on `flake.lock`, the target's own overrides, and the
tracked files. Another target's overrides don't count, and neither does the
`reason` or `detail` of an override. The tracked files are what Nix sees: they
include `nfu.toml`, and not untracked files or submodules.

A fresh clone can report `pending` for locks built elsewhere. So does a build
recorded by an earlier `nfu`, which didn't record the source. Run `nfu build`
again in both cases.

### Flags and automation

All five commands support `--json`. On success, stdout contains one JSON
object. Errors go to stderr as text, and with `--json` a failed command also
prints [one error object](#errors) on stdout. Use `-h` or `--help` for any command and
`nfu --version` or `nfu -V` for the version. Global `-v` or `--verbose` works
before or after the command. JSON mode disables live output.

`nfu` never asks for a password or passphrase. The commands it runs have no
terminal and no standard input, so a prompt fails at once instead of waiting.
For a private input, load your SSH key into `ssh-agent`, configure a Git
credential helper, or set `access-tokens` in your Nix configuration.

| Command | Useful JSON fields |
| --- | --- |
| `update` | `phase` (`preview` or `prepared`), `inputDiffs`, `flakeLockChanged`, `nfuLockChanged`, `previewReused`, `notes`, and `targets` |
| `build` | `phase` (`validated`), `outPaths`, `outLinks` (empty by default) |
| `status` | `lockPairStatus`, `lockPresent` (override lock only), `lastSuccessfulBuild`, `overrides`, `activeCount`, `lastFailureLog` |

`update` reports every target that it rechecked under `targets.<name>`, with
`transitions`, `activeOverrides`, `plannedLocalBuilds` and `notes`. The shape
is the same for one target and for several.

```bash
nfu update --dry-run --json | jq '.targets.myhost.activeOverrides'
```

#### Errors

| Exit code | `kind` | Meaning |
| --- | --- | --- |
| `0` | | The command succeeded. All three valid status states return `0`. |
| `1` | `failure` | Everything not listed below, such as invalid configuration, lock or history data, a flake or module error, a check or target that fails to build, a concurrent edit, or another run that holds the lock. |
| `2` | | Invalid CLI usage, such as combining `--locked` with `--input`. |
| `3` | `network` | The network, a binary cache or the release archive gave no answer. |
| `3` | `machine` | A command could not start, was killed or left its output open; `git` or `nix` is missing; Nix reported a full disk or an unreachable daemon; the dry run of a package that evaluates failed; or the file system reported an I/O error. |
| `4` | `no-acceptable-source` | Every fallback step failed, an override would force another package to be built locally, or `build` needs a binary that the locked source doesn't have. |
| `129`, `130`, `143` | `interrupted` | `SIGHUP`, `SIGINT` or `SIGTERM` stopped the run. |

Exit `3` means that nothing was decided about the packages, so it makes sense
to retry once the network or the machine works. Exit `4` means that someone has
to decide, for example to permit a local build or to wait for a cache.

With `--json`, a failed command prints one object on stdout:

```json
{
  "error": {
    "kind": "no-acceptable-source",
    "message": "...",
    "logPath": "/path/to/repo/.git/nfu/last-failure.log"
  }
}
```

`message` is the text on stderr without the note about the log, and `logPath`
is `null` when nothing was logged. A usage error (exit `2`) stays text, because
the arguments could not be read. Without `--json`, a failed command prints
nothing on stdout.

For example, to require a local validation in a Bash script with `jq`, check
the status field explicitly.

```bash
set -o pipefail
nfu status --json | jq -e '.lockPairStatus == "validated"'
```

#### Custom build commands

For a live target build with `nfu build -v`, set the top-level TOML key
`build_command = "nom"` or use an argument list such as
`build_command = ["nom", "build", "-L", "{target}"]`. Install the executable
on your `PATH`. The Nix module equivalent is `programs.nfu.buildCommand`.

`nfu` expands `{target}` to the installable and controls the output link and
lock flags. It uses standard `nix build` when you omit `-v` or use `--json`.
The command has no standard input and no controlling terminal, so it can't
prompt, for example for a `sudo` password.

Builds and evaluations can run as long as their direct subprocess is alive.
After it exits, `nfu` waits up to five seconds for stdout and stderr to
close, then stops the process group and reports any open streams. If your
wrapper starts detached work, redirect or close both streams. A process
that leaves the group can outlive it.

## Configuration

Keep the target definitions and lock path in `nfu.toml`. You can also set
package and fallback policies in a [Nix module](#nix-modules).

### TOML settings

This example manages one package on a NixOS host with no secondary input.
Place top-level keys before the first table. Unknown keys fail parsing.

```toml
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"

[targets.myhost]
type = "nixos"
attr = "nixosConfigurations.myhost"
checks = true

[fallback]
enable = true
order = ["primary", "last_known_good"]

[packages]
mode = "explicit"
include = ["chromium"]
```

`lock_file` defaults to `nfu.lock`. To store it elsewhere, use a path
relative to the repository root, such as `locks/nfu.lock`, and adjust the
overlay's `lockFile` to point to the same file. You can also set a top-level
[`build_command`](#custom-build-commands).

Use regular files for the configuration and locks. `nfu` rejects symlinks,
absolute lock paths, parent traversal, Git pathspecs, `.git`, and the
reserved names `flake.nix`, `flake.lock`, and `nfu.toml` for the override
lock. New files respect the process `umask`.

#### Targets

Each `[targets.NAME]` needs a `type` and a flake output `attr`. Omit the
`.#` prefix. The build uses the suffix for that type.

| `type` | Example `attr` | Build suffix |
| --- | --- | --- |
| `nixos` | `nixosConfigurations.myhost` | `.config.system.build.toplevel` |
| `darwin` | `darwinConfigurations.mac` | `.system` |
| `home-manager` | `homeConfigurations."user@host"` | `.activationPackage` |
| `flake-attr` | `packages.x86_64-linux.default` | None |

Set `checks = false` to skip `nix flake check` for a target. The final build
still runs. `checks` defaults to `true`.

Package checks use `<attr>.pkgs` on system and Home Manager targets. Set
`pkgs_attr` to use another package set. A `flake-attr` target needs
`pkgs_attr` only for per-package checks.

### Managed packages

- **Explicit mode** checks only package attributes in `packages.include`.
  An empty list manages no packages. A hand-written file that omits
  `packages.mode` defaults to `explicit`.
- **Auto mode** looks for independent applications in Home Manager's
  `home.packages` and enabled programs. Use standalone Home Manager or set
  `home-manager.useGlobalPkgs = true` when embedding it in NixOS or
  nix-darwin. Hosts without Home Manager can use explicit mode.

Automatic discovery recognizes packages taken from the module's `pkgs`
argument. With `pkgs` from a `let` in `flake.nix`, the same package is left out
without a warning; list it in `include`.

Automatic discovery uses package metadata and can skip customized packages.
It doesn't scan `environment.systemPackages`. Use `include` for extra packages
and `exclude` to filter automatic discovery. An explicit inclusion wins
over an exclusion.

A package that fails to evaluate with a type error stops automatic discovery:
fix it, or use explicit mode and list your packages, so that `nfu` can find it
and use a fallback.

A package that fails to evaluate can also leave discovery without its name,
for example one that nixpkgs removed. `update` and `build` stop, and evaluate
the target once more to report what Nix says about it.

To customize a package, add a policy table. For a nested package, quote the
attribute path as in `[packages.policy."kdePackages.kate"]`.

```toml
[packages.policy.chromium]
allow_local_build = false
```

- `allow_local_build = true` accepts a planned local build at the
  `primary` step, before trying any alternatives. By default, `nfu` permits
  this for packages marked `meta.unfree` and automatically detected
  `.fhs` variants. You can also allow builds later in the fallback order.
- `check_attr` adds a second attribute to probe alongside the package.
  For example, `check_attr = "vscode.fhs"` under `[packages.policy.vscode]`
  checks both `vscode` and `vscode.fhs`. A policy entry alone doesn't add
  the package to the managed list.

### Inputs and fallback order

Use root input names from your flake. `inputs.primary` defaults to
`nixpkgs` and must be present in `flake.lock` unless you use a `flake-attr`
target without managed packages.

During initialization, `nfu` prefers `nixpkgs`, then a name containing
`nixpkgs`. It also looks for a separate input named `secondary`,
`nixpkgs-stable`, or `stable`. Omit `inputs.secondary` or set it to `""`
to disable it in TOML.

Without an `order`, `nfu` tries `primary`, then `last_known_good`, then
`secondary` if configured. An explicit `order` replaces this list. It must
start with `primary` and contain no duplicate steps. Adding a secondary input
won't change an explicit order.

For example, if your flake has a `nixpkgs-stable` input, replace the
`[inputs]` and `[fallback]` tables to try the release archive before local
history and the second input.

```toml
[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[fallback]
order = [
  "primary",
  "cache:https://cache.nixos.org",
  "last_known_good",
  "secondary",
]
```

Each package starts at the beginning of the list. The first acceptable
source wins. If every step fails for any managed package, preparation stops
without writing the checkout locks.

A step fails when the package doesn't evaluate there, or needs a local build
where a binary is required. A package that throws, as a broken or unsupported
one does, is one that doesn't evaluate. So is one with a type error, as long as
the target's package set still evaluates without it. If the package set
doesn't, the flake or a module is at fault and preparation stops.

A fallback records a problem with a package. A failure that says nothing
about the package stops preparation instead: a command that can't start or is
killed by a signal, or a failed dry run of a package that Nix evaluates, as
happens when the daemon is unreachable or the disk is full. Fix the machine
and run the command again.

A network or cache error that Nix reports also stops preparation, even if Nix
exits successfully. A download that Nix retried and recovered doesn't count.

| Step | What `nfu` tries |
| --- | --- |
| `primary` | The candidate primary input. Check evaluation and Nix's build plan. |
| `cache:<url>` | Earlier releases of the primary channel with all runtime dependencies available on the named cache. |
| `last_known_good` | The last locally validated primary source for this target, input, and package, evaluated with the current configuration. |
| `secondary` | The named secondary input, if configured and locked. |
| `build` | Allow a local build of the primary package at this point. The actual build runs during `nfu build`. |

For example, `["primary", "last_known_good", "build"]` tries a previously
validated revision before allowing compilation. Set `allow_local_build` to
`false` for packages that would otherwise allow a build at `primary`.

With `order = ["primary"]`, package checks still apply. The primary probe
allows local derivations marked `preferLocalBuild = true` or
`allowSubstitutes = false`. All three alternate sources require a plan with
**no** local builds.

With `fallback.enable = false`, preparation skips package selection and
clears the target's overrides. The build can compile locally and still
checks explicitly included packages.

#### Earlier releases and binary caches

A `cache:<url>` step searches up to ten earlier releases of the same channel,
newest first. This works on the first update, before any local history
exists. Use different HTTP or HTTPS URLs to try more than one cache.

The original and resolved inputs must identify the official
`github:NixOS/nixpkgs` repository. For a recognized channel such as
`nixos-unstable`, `nfu` uses `curl` to read the public `nix-releases` S3 index,
verifies full revisions, and asks Nix for pinned sources. It skips forks,
ambiguous channels, and revisions missing from the index.

Each candidate must pass two checks in order.

1. Nix must be able to use the local store and your configured substituters
   without building anything locally. Adding a URL to `order` doesn't change
   your Nix substituters or trust settings. If a local build is necessary,
   `nfu` skips the remote query for this candidate.
2. The named cache must contain the checked outputs and their entire runtime
   closure, including paths already installed locally. A confirmed miss
   moves to the next candidate. An inconclusive query stops preparation.

Use `nfu update -v` to see rejected attempts, skipped queries, and archive
lookup costs. Cache labels omit credentials and query parameters.

### Nix modules

Import the module for your platform and enable `programs.nfu` to install
the CLI and expose policy settings to `nfu`.

| Target | Module | Where to apply the overlay |
| --- | --- | --- |
| [NixOS](../examples/nixos/flake.nix) | `inputs.nfu.nixosModules.default` | `nixpkgs.overlays` or `programs.nfu.applyOverlay` |
| nix-darwin | `inputs.nfu.darwinModules.default` | `nixpkgs.overlays` or `programs.nfu.applyOverlay` |
| [Standalone Home Manager](../examples/home-manager/flake.nix) | `inputs.nfu.homeManagerModules.default` | The `pkgs` passed to `homeManagerConfiguration` |

The linked examples show how to integrate the modules into an existing
configuration. They expect the `nfu.lock` created by [`init`](#initialization).
The `lockFile`, `target` and `applyOverlay` options exist only in the NixOS and
nix-darwin modules. With Home Manager, pass `lockFile` and `target` to
`nfu.lib.mkOverlay`, which with `nfu.lib.readLock` is all that `nfu.lib` offers.

If you already applied the overlay as in the [README](../README.md),
leave `applyOverlay` at its default of `false`. For automatic registration
on NixOS or nix-darwin, pass the flake inputs through `specialArgs` and set
`lockFile` and `target`. Choose one registration method per package set.

For example, use these settings inside `nixpkgs.lib.nixosSystem` in
`flake.nix`, with `@inputs` bound in `outputs`.

```nix
specialArgs = { inherit inputs; };
modules = [
  ./configuration.nix
  inputs.nfu.nixosModules.default
  {
    programs.nfu = {
      enable = true;
      applyOverlay = true;
      lockFile = ./nfu.lock;
      target = "myhost";
      packages = {
        mode = "explicit";
        include = [ "chromium" ];
        policy.chromium.allowLocalBuild = false;
      };
      fallback.order = [ "primary" "last_known_good" ];
    };
  }
];
```

The enabled module exports only explicitly set policy options in its
version 1 specification. Explicit module settings override TOML, followed by
defaults. Lists replace the entire TOML list. An explicit empty list or
`null` clears an inherited value where the option permits it. Setting
`fallback.enable = false` in either source disables fallbacks.

### Overlays and multiple hosts

Apply `nfu.lib.mkOverlay` to the same package set that your target exposes.
Use the full flake `inputs`, set `lockFile` relative to the Nix file that
contains the overlay, and match `target` to the key in `nfu.toml`. From
`overlays/default.nix`, for example, use `lockFile = ../nfu.lock;`.

`target` is required: the overlay applies the overrides of that target and no
other. Nested overrides such as `kdePackages.kate` replace one
leaf and preserve its siblings. The overlay rejects overlapping paths like
`kdePackages` and `kdePackages.kate`, and paths under an excluded parent in
the overlay's `exclude` list.

A fallback package comes from another `nixpkgs`, imported with the settings you
set in `nixpkgs.config`, such as `allowUnfree` or `cudaSupport`. It keeps that
revision's own defaults, so a setting you wrote with the same value as the
default of your primary `nixpkgs` isn't passed on. Your overlays don't apply
to it.

An override also changes the packages that depend on it: the overlaid package
set builds them against the fallback, and no cache may hold that combination.
When there are overrides, `update` checks the managed packages again with all
of them applied. It fails if one that `build` needs as a binary would be built,
and names it and the override. Allow a local build of that package, for
example with `allow_local_build = true`, or stop managing one of the two.
Packages that you don't manage aren't checked.

For multiple hosts, add a `[targets.NAME]` table and a matching overlay for
each host. The hosts share `flake.lock`, so update them together and then
build each one. To keep the existing pins, add `--locked`.

```bash
nfu update
git diff HEAD -- flake.lock nfu.lock
nfu build --target desktop
nfu build --target laptop
```

A validation belongs to one target. It survives a change to another target's
overrides, but not a change to the shared `flake.lock` or to tracked files.

## Standalone application flakes

For a custom flake output, point `--attr` at the installable. In an existing
Git flake with a committed `flake.lock`, you can use this workflow without
a system module or overlay.

```bash
nfu init --attr packages.x86_64-linux.default
git add nfu.toml nfu.lock
nfu update
git diff HEAD -- flake.lock nfu.lock
nfu build
```

This creates a `flake-attr` target named `default`. Use `--target NAME` to
choose another name. By default, `include = []` means no per-package
fallbacks. The empty-list warning is expected in this mode.

For per-package fallbacks, add `--pkgs-attr packages.x86_64-linux` during
initialization. Apply the overlay when importing `nixpkgs`, expose the
managed attributes under that package set, and list their names in
`packages.include`. See the [minimal flake](../examples/minimal/flake.nix)
and its [configuration](../examples/minimal/nfu.toml).

`--pkgs-attr` requires `--attr`. Combining `--attr` with `--mode auto` exits
with code `2`.

### Hybrid flakes and channel entry points

`nfu` updates Git flakes. If you also support channel users, let `default.nix`
accept a package set and default to the caller's `<nixpkgs>`.

```nix
# default.nix
{ pkgs ? import <nixpkgs> { } }:
pkgs.hello
```

Pass the package set with the overlay from `flake.nix`. Exposing `hello`
alongside `default` lets `nfu` check the package by name.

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
            target = "default";
          })
        ];
      };
    in
    {
      packages.${system} = {
        default = import ./default.nix { inherit pkgs; };
        inherit (pkgs) hello;
      };
    };
}
```

`nix-build` uses the channel unless you supply `pkgs`. Flake builds use the
pinned inputs and overrides. `nfu` leaves `nix-channel` profiles alone.

## Validation, receipts, and NixOS workflow

`update` and `build` use temporary Git worktrees at `HEAD` that get the tracked
files as they are on disk, including new files added with `git add`. Stage any
new source files your flake needs. The CLI leaves your index and
branch untouched. It never commits changes or activates a system.

Git hooks don't run in a temporary worktree, and submodules aren't checked out
there. Nix leaves submodules out of a flake's source by default, so `nfu`
works with such repositories and skips uncommitted submodule changes. It
refuses a flake that sets `inputs.self.submodules = true`.

Ctrl-C, `SIGTERM`, and `SIGHUP` stop the running command and remove the
temporary worktree. `SIGHUP` stays ignored if it already is, as under `nohup`.
The run then exits with 128 plus the number of the first signal: 129, 130,
or 143. A second signal kills the running command and exits at once with 128
plus its own number. The next run removes any worktree left behind in this
repository.

Before writing, `update` rechecks `HEAD`, both locks and `nfu.toml` for
concurrent edits, and `rollback` rechecks `HEAD` and both locks. `build` does
not stop if the checkout changes while it runs: it records what it built, and
`status` compares that with the checkout.
`nfu` writes each file separately. If the second write fails, it tries to
restore the first file and reports any recovery failure. Check both files
if a write is interrupted.

Preparation can evaluate the target and inspect its build plan. Only a
successful build records a validation receipt. It includes the target,
installable, and BLAKE3 digests of `flake.lock` (`flakeLockBlake3`), of the
target's overrides (`overridesBlake3`) and of the tracked files that were
built (`sourceBlake3`). History also records which source
each managed package used. A validated earlier release can become the last
known good source. A secondary build preserves the previous primary record.

A history line that `nfu` can't read, because it is damaged, has an unknown
`schemaVersion` or lacks a required field, is skipped and left in the file.
Each run that reads the history warns about such lines on stderr, also with
`--json`. A build that one of them recorded no longer counts, so `status` can
show `pending` and `last_known_good` may miss it. Deleting those lines
silences the warning.

### NixOS and native command comparison

| Task | Native Nix or NixOS | With `nfu` |
| --- | --- | --- |
| Refresh all pins | `nix flake update` | `nfu update` also selects package overrides. |
| Fill missing pins | `nix flake lock` | Run `nix flake lock`, then `nfu update --locked`. |
| Review changes | `git diff HEAD` | `git diff HEAD` |
| Build with an output link | `nixos-rebuild build --flake .#myhost` | `nfu build --out-link result` also records validation. |
| Activate manually | `sudo nixos-rebuild switch --flake .#myhost` | Use the same command after reviewing and building. |

### Local state

Local data lives under `.git/nfu/` in a regular checkout. Linked worktrees
share some files through Git's common directory.

| File | Scope | Contents |
| --- | --- | --- |
| `preview.json` | Checkout | The latest reusable dry run. |
| `last-update.json` | Checkout | Package checks from a previous update. |
| `run.lock` | Repository | Prevents concurrent writes. |
| `release-cache.json` | Repository | Cached release archive data. |
| `history.jsonl` | Repository | Successful build receipts and per-package sources. It is only appended to. |
| `last-failure.log` | Repository | Diagnostics for the last recorded failure, when available. |

When the pins, locks, tracked sources, configuration, and Nix settings match,
a regular update can skip repeat checks for healthy primary packages. It
rechecks active fallbacks and pending local builds. This optimization is
separate from [preview reuse](#previews). Use `nfu update --locked --dry-run`
for a fresh check without changing input pins or writing the checkout locks.

### Override lock format

Commit `nfu.lock` alongside `flake.lock`. It lists the overrides of each
target:

```json
{
  "targets": {
    "myhost": {
      "overrides": {
        "hello": {
          "input": "nixpkgs-stable",
          "reason": "eval-failure",
          "source": "input"
        }
      }
    }
  },
  "version": 1
}
```

An `input` override refers to a flake input by name. A `release` or
`last-known-good` override contains the pinned source, so another checkout can
evaluate it without your history or the release index. `reason` is
`cache-miss` or `eval-failure`. `detail` is a sentence that `nfu` writes about
the fallback step and the kind of problem. It never holds Nix output, which
stays in the local diagnostic log.

The CLI and `nfu.lib.readLock` validate every target, including inactive
ones. Both reject unknown keys even when their value is `null`. The
`version` field must be the JSON integer `1`. The smallest valid lock is
`{"version": 1}`.

| Object | Allowed keys |
| --- | --- |
| Root | `version`, `targets` |
| `targets.<target>` | `overrides` |
| Every override | `source`, `reason` (required), `detail`, plus the keys for that source below |
| `source = "input"` | `input` |
| `source = "release"` | `locked` |
| `source = "last-known-good"` | `locked` |
| `locked` | `type`, `owner`, `repo`, `rev`, `narHash`, `url`, `host`, `dir`, `ref`, `path` |

An input name can't be empty, and both readers keep it as written. Pinned
sources require `type`, `narHash`, and the fields for their fetcher. A release
also requires `rev`. See the [shared lock examples](../tests/fixtures/lock-v1)
for valid and invalid variants.

#### A lock that does not match

The CLI reads the lock, and so does the `nfu` input of your flake when Nix
evaluates it. If either says that the file does not match its version of
`nfu`, the two come from different versions, or the file predates the current
format. Update the input with `nix flake update nfu`. Otherwise recreate the
lock, which drops its overrides until the next update. In the flake directory,
with your configured lock path:

```bash
echo '{"targets":{},"version":1}' > nfu.lock && nfu update
```

## Recovery

For a failed build, check `nfu status -v` and inspect the diagnostic log if
listed. A successful update or build clears the log.

| Symptom | What to do |
| --- | --- |
| No packages discovered | Check [package mode](#managed-packages) and the target. Try an explicit list. |
| Cannot verify an override | Check `lockFile`, the overlay's `target`, and the package set your target actually uses. |
| The lock does not match this version of `nfu` | See [A lock that does not match](#a-lock-that-does-not-match). |
| The flake needs new inputs | Run `nix flake lock`, then `nfu update --locked` to keep existing pins. |
| A binary is no longer available | Run `nfu update --locked -v` to reconsider fallbacks. Review the diff and build again. |
| A build failed for a transient reason | Retry `nfu build` to keep the exact lock pair. |

### Restore locks from Git

**Rollback can discard uncommitted work.** Inspect both staged and unstaged
changes first. Substitute your configured lock path if needed.

```bash
git diff --cached -- flake.lock nfu.lock
git diff -- flake.lock nfu.lock
```

`nfu rollback` restores both locks, or one input with `--input NAME`. It works
offline and restores files in the working tree. **Staged changes remain in the
index.** For example, `git status --short` can show `MM nfu.lock` even when
`git diff HEAD` is empty. In that case, review both diffs again. Use
`git add nfu.lock` if you want the index to match the restored file.

| Current state | `nfu rollback` | `nfu rollback --input NAME` |
| --- | --- | --- |
| Either lock has staged or unstaged changes, including a tracked deletion | Restore both locks from `HEAD`. | If the override lock or what the input resolves to changed, restore from `HEAD`. Otherwise, as for clean locks. |
| Both locks are clean | Restore both from the parent of the last commit that changed either lock. | Restore the input from the parent of the last commit that changed what it resolves to. |

`rollback` undoes one step. With `--input`, commits that changed only other
inputs don't count, and the message names the commit that it went back
before. If no commit changed what the input resolves to, it says so and
changes nothing.

The selected Git revision must contain `flake.lock`. If it predates
`nfu.lock`, rollback uses an empty override lock. To recover a deleted
`flake.lock`, leave out `--input`: a single-input rollback needs the current
file.

Rollback refuses to restore an override lock that this version can't read. The
message names the revision and gives the command that restores only
`flake.lock` from it, followed by `nfu update --locked` to choose the overrides
again.

`--input NAME` includes the input's transitive dependencies. It also
restores the override lock if you revert the primary or secondary input,
if either version of the override lock references that input, or if either
contains a release or last-known-good pin. Review the restored pair and run
`nfu build` before activating.
