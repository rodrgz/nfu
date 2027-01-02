# nfu reference

Start with the [GNU Hello tutorial](tutorial.md) or follow the
[setup guide](../README.md#getting-started) for an existing NixOS host.

| Section | Topics |
| --- | --- |
| [Commands](#commands) | [init](#nfu-init), [update](#nfu-update), [build](#nfu-build), [status](#nfu-status), [rollback](#nfu-rollback), [NixOS commands](#nixos-commands) |
| [Automation](#automation) | [JSON output](#json-output), [exit codes](#exit-codes) |
| [Configuration](#configuration) | [The `nfu` output](#the-nfu-output), [targets](#targets), [several hosts](#several-hosts), [policy](#policy), [managed packages](#managed-packages), [fallback order](#fallback-order), [build command](#build-command) |
| [Nix integration](#nix-integration) | [Overlay](#overlay), [module options](#nix-module), [module installation](#install-with-a-nix-module), [standalone flakes](#standalone-flakes), [channels](#flakes-with-a-channel-entry-point) |
| [Files](#files) | [nfu.lock](#nfulock), [local state](#local-state) |
| [Troubleshooting](#troubleshooting) | Package discovery, build failures, and lockfile recovery |

## Commands

Run `nfu` in a Git repository with `flake.nix` at its root. Outside a Git
flake, set `FLAKE` to the repository directory. The current flake takes
precedence. If Git can't read the current repository, for example because
another user owns it, `nfu` fails and ignores `FLAKE`.

`update` and `build` require at least one commit. Both read tracked files
from disk, including staged and unstaged edits. Run `git add` on new files
first. The **lock pair** consists of `flake.lock` (input revisions) and
[`nfu.lock`](#nfulock) (package overrides).

| Option | Effect |
| --- | --- |
| `--json` | Print [one JSON object](#json-output) on stdout and suppress progress. |
| `-v`, `--verbose` | Show update decisions and timings, stream build output, or show override details in `status`. |
| `-h`, `--help` | Show help for the command. Use `nfu --version` for the CLI version. |

### `nfu init`

Add an empty `nfu.lock` if missing, and print what to add to `flake.nix`:
the `nfu` input, the [module](#nix-module) and the [`nfu` output](#the-nfu-output),
followed by the [remaining steps](../README.md#3-validate-the-setup). `init`
never edits `flake.nix`. If the flake already has a valid `nfu` output with
the selected target, `init` says so and prints only the remaining steps. If
the output is there but fails or is invalid, `init` warns and says why.

| Option | Effect |
| --- | --- |
| `--target NAME` | Select a host or home. With `--attr`, name the target, which is `default` otherwise. |
| `--mode MODE` | Select [managed packages](#managed-packages) with `auto` or `explicit`. Hosts and homes default to `auto`. With `--attr`, only `explicit` is valid. |
| `--attr ATTR` | Print an entry of `nfu.targets` for a [standalone flake output](#standalone-flakes) instead of the module. |
| `--pkgs-attr ATTR` | Specify the package set of that entry. Requires `--attr`. |
| `--force` | **Replace `nfu.lock` with an empty one, discarding all overrides.** |

- Without `--target` or `--attr`, `init` selects the first entry
  it finds in `nixosConfigurations`, `darwinConfigurations`, then
  `homeConfigurations`. If discovery fails, it warns and assumes
  `nixosConfigurations.NAME`, using `default` when you omit the name.
- `init` looks in `flake.lock` for `nixpkgs`, then for the first
  input whose name contains `nixpkgs`. It defaults to `nixpkgs` if neither
  exists. It also looks for a separate input named `nixpkgs-stable`,
  `stable`, or `secondary`.

### `nfu update`

Refresh inputs and select [fallbacks](#fallback-order) for
[managed packages](#managed-packages). By default, `update` checks all
targets and removes overrides for deleted targets. If any check fails,
both lockfiles stay unchanged. It reads the [targets](#targets) after
refreshing the inputs. If it can't read the `nfu` output, it stops and
changes nothing.

You can edit the repository while `update` runs. An edit of a tracked file
stops it, with both lockfiles unchanged, only if it changes the entry or the
policy of a target being updated, or, without `--target`, adds or removes a
target. It also stops if `nfu` can't read them again after the edit, for example
after a change of the flake inputs. Run `nfu update` again then. Other edits,
such as a new system package, don't stop it. A new commit or an edit of a
lockfile always does.

| Option | Effect |
| --- | --- |
| `--input NAME` | Refresh only this input. Repeat the option to select several inputs. |
| `--target NAME` | Check one target and preserve [other targets' overrides](#several-hosts). |
| `--locked` | Reevaluate overrides using the existing `flake.lock`. Incompatible with `--input`. |
| `--dry-run` | Save a reusable preview and leave both lockfiles unchanged. |

Updates start from the files on disk, so you can refresh inputs one at
a time. If `update` creates `flake.lock`, run `git add flake.lock` before
[reviewing the diff](../README.md#everyday-use) with `git diff HEAD`.

#### Read the update report

| Label | Meaning |
| --- | --- |
| `[opened]` | New override. |
| `[kept]` | Same fallback as before. |
| `[switched]` | Different fallback. |
| `[removed]` | Override removed for the reason shown. |

`Inputs` shows the old and new revision of each input that changed, or
whatever else differs in its locked source. `input/child` names an input of
an input that stayed the same.

`Pending build validation` lists packages that may need a local build.

#### Preview an update

Run `nfu update --dry-run` for a fresh preview. Omit `--dry-run` on the
next run to reuse it and skip the upstream and cache queries.
Changes to the target, input selection, refresh mode, `HEAD`, lockfiles,
tracked files such as `flake.nix`, history, or Nix settings invalidate the
preview. The comparison excludes Nix access tokens.

Even a dry run can download or build dependencies during Nix evaluation,
for example with import from derivation.

### `nfu build`

Build one target with the current lock pair. `build` never changes inputs
or overrides. Only a successful build writes to [local history](#local-state).

| Option | Effect |
| --- | --- |
| `--target NAME` | Select the target. Required with [several targets](#several-hosts). |
| `--out-link PATH` | Link the output relative to the repository root. Additional outputs get suffixes such as `-dev`. Only symlinks can be replaced. |

By default, `build` prints store paths and leaves `result` untouched.
Before building the target, `nfu` runs these checks in order.

1. Verify that `flake.lock` matches the flake inputs and that the target
   uses the recorded overrides.
2. Fetch required binaries and build explicitly included packages when
   local builds are allowed, even if the target doesn't use those packages.
3. Run `nix flake check` if the target's [`checks`](#targets) is on, which
   by default it is only for `flake-attr` targets.

### `nfu status`

Show validation status, the last successful build, active overrides, and
the repository's last failure log path. With several targets, specify
`--target NAME`.

| Lock pair | Meaning |
| --- | --- |
| `missing` | At least one lockfile is missing. |
| `pending` | No local build matches this target and lock pair. |
| `source-changed` | A local build matches the pair, but the tracked source files differ. |
| `validated` | A local build matches both the pair and the tracked source files. |
| `unknown` | Nix could not evaluate the configuration, so nothing was compared. |

Validation includes tracked files such as `flake.nix`. Untracked files,
submodules, and other targets' overrides don't affect it. See
[build receipts](architecture.md#receipts) for the exact comparison.

If Nix can't evaluate the `nfu` output, for example because of a syntax
error, a missing or outdated `flake.lock`, or no network, `status` still
succeeds. It shows what `nfu.lock` and the local history say about the
target, reports the lock pair as `unknown` or `missing`, and prints why the
configuration could not be read. The target is then the one of `--target`, or
the only one that `nfu.lock` and the history know. If they know several or
none, pass `--target`. A flake that evaluates but has no `nfu` output, an
invalid one, or no such target is an error.

Nix sees only files that Git tracks. After the first `nfu update` of a flake
without a `flake.lock`, run `git add flake.lock`, or `status` reports
`unknown`.

### `nfu rollback`

Restore lockfiles in the working tree from Git without network access.
`rollback` reads only Git and the lockfiles. It never runs Nix and needs no
configuration, so it works while the `nfu` output is missing or invalid or
`flake.nix` fails to evaluate.
**A full rollback discards uncommitted edits to both lockfiles.** Review
the changes with `git diff HEAD -- flake.lock nfu.lock` before proceeding.

| Command | When to restore from `HEAD` | Otherwise restore from |
| --- | --- | --- |
| `nfu rollback` | Either lockfile has uncommitted changes. | The parent of the last commit that changed either lockfile. |
| `nfu rollback --input NAME` | The selected input or `nfu.lock` has uncommitted changes. | The parent of the last commit that changed the selected input. |

With `--input`, `rollback` restores the selected input and its dependencies.
It also restores **all of `nfu.lock`** if, in the current file or the one it
would restore, any target records the input as [`primary`](#nfulock) or has
an override that takes its package from the input. Release and
last-known-good overrides depend on the recorded `primary`. A `nfu.lock`
that can't be read also counts, because it might depend on the input.
Otherwise `nfu.lock` stays as it is. Omit `--input` to recover a deleted
`flake.lock`.

An input that `follows` another one doesn't count as changed when only the
followed input did. Roll back the followed input or the whole update.

`rollback --input x` stops without writing anything when restoring `x` would
also change another root input, as when that input `follows` `x` or one of
the inputs of `x`. Run `nfu rollback` instead, which restores both
lockfiles.

The source commit must contain `flake.lock`. A missing `nfu.lock` becomes
an empty override lock. An incompatible one stops rollback before either
write. The error explains how to restore `flake.lock` alone.

Rollback leaves the Git index unchanged. Review the diff, stage restored
files again if needed, and run `nfu build` before activation.

### NixOS commands

| Task | Without `nfu` | With `nfu` |
| --- | --- | --- |
| Update all inputs | `nix flake update` | `nfu update` |
| Lock a new input | `nix flake lock` | `nix flake lock`, then `nfu update --locked` |
| Review | `git diff HEAD` | `git diff HEAD` |
| Build | `nixos-rebuild build --flake .#myhost` | `nfu build --out-link result` |
| Activate | `sudo nixos-rebuild switch --flake .#myhost` | Run the same activation command after a successful build. |

## Automation

### JSON output

Check `lockPairStatus` in scripts. A successful `status` command exits
with `0` in every [validation state](#nfu-status).

```bash
nfu update --dry-run --json | jq '.targets.myhost.activeOverrides'
nfu status --json | jq -e '.lockPairStatus == "validated"'
```

| Command | Fields on success |
| --- | --- |
| `init` | `target`, `type`, `attr`, `primaryInput`, `secondaryInput`, `createdLock`, `discoveryWarning`, `configuredTargets` (the targets of a valid `nfu` output, or `null`) |
| `update` | `action`, `phase` (`preview` or `prepared`), `inputDiffs`, `flakeLockChanged`, `nfuLockChanged`, `previewReused`, `notes`, `targets` |
| `update` under `targets.NAME` | `transitions`, `activeOverrides`, `plannedLocalBuilds`, `notes` |
| `build` | `action`, `phase` (`validated`), `target`, `outPaths`, `outLinks` |
| `status` | `target`, `lockPairStatus`, `lockPresent` (for `nfu.lock`), `lastSuccessfulBuild`, `overrides`, `activeCount`, `lastFailureLog`, `configurationError` (why Nix could not read the `nfu` output, or `null`) |
| `rollback` | `mode` (`uncommitted`, `previous-lock`, or `noop`), `message` |

On failure, `nfu` writes an error object to stdout and a message to stderr.
`logPath` is `null` when no log exists. Argument errors produce plain text
only.

```json
{
  "error": {
    "kind": "no-acceptable-source",
    "message": "...",
    "logPath": "/path/to/repo/.git/nfu/last-failure.log"
  }
}
```

### Exit codes

| Code | `error.kind` | Meaning |
| --- | --- | --- |
| `0` | — | The command succeeded. |
| `1` | `failure` | Invalid configuration, an unreadable lockfile, a failed build, a concurrent run, or another general error. |
| `2` | — | Invalid options or arguments. |
| `3` | `network` | A network or binary cache request failed, or Git couldn't read a remote repository, for example without credentials. |
| `3` | `machine` | A local program, the filesystem, or the Nix daemon failed. |
| `4` | `no-acceptable-source` | No source satisfies the package policy. |
| `129`, `130`, `143` | `interrupted` | `SIGHUP`, `SIGINT` (Ctrl-C), or `SIGTERM` interrupted the run. |

For code `3`, resolve the infrastructure problem and retry. For code `4`,
review the [fallback order](#fallback-order), allow a local build if the
package evaluates, or wait for a cached binary.

## Configuration

The configuration is part of the flake. The [`nfu` output](#the-nfu-output)
names the [targets](#targets). The [policy](#policy) of a target is set in
`programs.nfu` or in its entry of that output.

Both lockfiles must be regular files inside the repository. Symbolic links
are invalid.

`nfu` no longer reads `nfu.toml`. While a file of that name is at the
repository root, `init`, `update`, `build` and `status` stop. Move the
targets to `nfu.targets`, and the policy to `programs.nfu` or to the
target's entry, then delete the file. `rollback` ignores it.

- If `lock_file` names another path, move that file to `nfu.lock` at the
  repository root and change `lockFile` in the module or overlay.
- `checks` is now off by default for hosts and homes. To keep them, set
  `checks = true` in the entry.

### The `nfu` output

```nix
{
  outputs =
    { self, nixpkgs, nfu, ... }:
    {
      # nixosConfigurations and so on

      nfu.targets = nfu.lib.hosts self // {
        hello = {
          attr = "packages.x86_64-linux.hello";
          pkgsAttr = "packages.x86_64-linux";
          packages = {
            mode = "explicit";
            include = [ "hello" ];
          };
        };
      };
    };
}
```

The output holds only `targets`, and needs at least one. Unknown keys are
errors. `nfu` evaluates it once per run, from the
files on disk, and the evaluation must not have to change `flake.lock`. To
check it by hand, run the command that `nfu` runs:

```bash
nix eval --json .#.nfu
```

The leading dot matters: `.#nfu` is a package named `nfu` if the flake
exports one.

`nix flake check` warns about `unknown flake output 'nfu'`. The warning is
harmless.

Don't write the outputs as a `rec` set. Inside it, the `nfu` output would
hide the `nfu` input, so `nfu.lib` would not be found. Use `let` for values
that the outputs share.

### Targets

Each entry of `nfu.targets` defines one output to update and build. Use its
name for `--target` and as the overlay's `target`. Quote names with special
characters, as in `nfu.targets."user@host"`.

| Key | Default | Meaning |
| --- | --- | --- |
| `attr` | Required | Flake output path without `.#`, such as `nixosConfigurations.myhost` or `homeConfigurations."user@host"`. |
| `pkgsAttr` | `ATTR.pkgs` for hosts and homes | Package set for managed packages. Other targets have no default. |
| `checks` | `false` for hosts and homes, `true` otherwise | Run `nix flake check` before building the target. Off for hosts so that one broken host does not block building the others. |
| `inputs`, `fallback`, `packages`, `buildCommand` | Those of the [module](#nix-module) | The [policy](#policy) of a target without the module. |

In these paths, `ATTR` stands for the configured `attr`. The kind of the
target comes from the second-to-last part of `attr`:

| `attr` | Kind | Output to build |
| --- | --- | --- |
| `nixosConfigurations.NAME` | `nixos` | `ATTR.config.system.build.toplevel` |
| `darwinConfigurations.NAME` | `darwin` | `ATTR.system` |
| `homeConfigurations.NAME`, also under `legacyPackages.SYSTEM` | `home-manager` | `ATTR.activationPackage` |
| Anything else | `flake-attr` | `ATTR` |

#### Several hosts

`nfu.lib.hosts self` returns `{ attr = ...; }` for each name in
`nixosConfigurations`, `darwinConfigurations` and `homeConfigurations`. It
reads only the names, so a host that does not evaluate does not make it fail.

```nix
# Only the NixOS hosts.
nfu.targets = nfu.lib.hosts { inherit (self) nixosConfigurations; };
```

```nix
# Every host but one.
nfu.targets = removeAttrs (nfu.lib.hosts self) [ "iso" ];
```

A name in more than one section is an error. Pass only one section, or take
the name out of all but one and add the others under new names, as in
`// { other-name.attr = "homeConfigurations.name"; }`. To add a setting to
one host, use the module, or replace its entry:
`// { myhost = { attr = "nixosConfigurations.myhost"; checks = true; }; }`.

Give each host an overlay with its own target name. All hosts share
`flake.lock`. Follow the [usual workflow](../README.md#everyday-use),
running `nfu build --target NAME` once per host.

Hosts can share a module that sets `programs.nfu`. The module system merges
lists, so a host that sets `packages.include` adds to the shared list. That
includes `fallback.order`: set it in one place only, or replace it with
`lib.mkForce`. `target` differs per host; `config.networking.hostName` is a
natural value when the targets are named after the hosts.

If `nfu update --target NAME` changes the shared pins, it lists the hosts
that still need checking. Changing only one host's overrides leaves the
others' validation intact.

### Policy

| Key | Default | Meaning |
| --- | --- | --- |
| `buildCommand` | `nix build` | [Command](#build-command) for the target build in verbose mode. |
| `inputs.primary` | `"nixpkgs"` | Main package input. |
| `inputs.secondary` | None | Alternative package input. |
| `fallback.enable` | `true` | Set to `false` to clear overrides on update and allow local builds. |
| `fallback.order` | [Depends on inputs](#fallback-order) | Ordered list of sources to try per package. |
| `packages` | [See managed packages](#managed-packages) | Discovery settings and per-package policies. |

These are the [module options](#nix-module), with the same names and
defaults. Each target takes them from exactly one place, and the two are
never merged.

- If the target's configuration enables the module
  (`programs.nfu.enable = true`), the module is the source, including its
  defaults. An entry of that target that sets any of them is an error.
- Otherwise, and for every `flake-attr` target, the entry in `nfu.targets`
  is the source. It can set only some keys, at every level.

`nfu update -v` and `nfu build -v` say which one they used.

### Managed packages

Under `packages`, choose which attributes `nfu` checks.

| Key | Default | Meaning |
| --- | --- | --- |
| `mode` | `"explicit"` | Check only `include`. Set `"auto"` to also discover Home Manager applications. |
| `include` | `[]` | Always check these attributes, including nested paths such as `"kdePackages.kate"`. |
| `exclude` | `[]` | Skip discovered attributes unless listed in `include`. |

`auto` inspects `home.packages` and enabled programs in standalone Home
Manager or with `home-manager.useGlobalPkgs = true` on NixOS or nix-darwin.
Use `include` for `environment.systemPackages`, packages from a different
`pkgs`, and customized packages that discovery misses.

If discovery can't identify a failing package, fix the expression or
switch to `explicit` and list the affected packages to enable fallbacks.

#### Package policy

A `packages.policy.NAME` set applies only to a managed package.
`checkAttr` optionally checks a second attribute alongside the package.

```nix
packages.policy.vscode = {
  allowLocalBuild = false;
  checkAttr = "vscode.fhs";
};
```

`allowLocalBuild` defaults to `true` for unfree packages and automatically
detected `.fhs` variants, and `false` otherwise.

| Goal | `allowLocalBuild` | `fallback.order` |
| --- | --- | --- |
| Accept a local build of the primary package immediately | `true` | Any valid order |
| Compile only as a last resort | `false` | Put `"build"` last |
| Require a binary | `false` | Omit `"build"` |

The primary step also accepts derivations that set `preferLocalBuild = true`
or `allowSubstitutes = false`.

### Fallback order

A fallback supplies a managed package when the primary input fails.
`nfu` takes the first acceptable source in `fallback.order`. A custom list
replaces the default, must start with `"primary"`, and can't repeat a step.

| Step | Source |
| --- | --- |
| `primary` | Main package input. |
| `cache:URL` | Up to ten [earlier releases](#earlier-releases), newest first. |
| `last_known_good` | Most recent primary or release revision validated locally for this package, target, and primary input. |
| `secondary` | The input named by `inputs.secondary`, if configured. |
| `build` | Primary package, with permission to compile it during `nfu build`. |

When you omit `fallback.order`, it is `primary`,
`cache:https://cache.nixos.org`, `last_known_good`, then `secondary` if
configured. If you add a secondary input later, update any explicit order
yourself.

A package evaluation failure or a missing required binary advances to the
next step. An unreachable cache, a full disk, or a module error stops the
update.

If an override forces a managed package to compile against its policy,
`update` rejects the combination and names the packages. Allow a local build
for the dependent package or stop managing one of them. Unmanaged packages
can still compile.

#### Earlier releases

Each `cache:URL` step checks one HTTP or HTTPS cache for earlier releases
on the primary channel. It works before the first successful build.

- Use an official channel such as `github:NixOS/nixpkgs/nixos-unstable`.
  `nfu` skips forks, unsupported branches, and unpublished revisions.
- `nfu` fetches release metadata from the public `nix-releases` bucket
  with `curl`. Reports redact cache credentials and query parameters.
- The named cache must contain the package and all runtime dependencies.
  Your current Nix settings must also supply those binaries. The step
  leaves your substituters unchanged.

### Build command

For `nfu build -v`, set `buildCommand` to a Nix-compatible executable
such as `"nom"` or an argument list with a `{target}` placeholder.

```nix
buildCommand = [ "nom" "build" "-L" "{target}" ];
```

`nfu` controls output links and lockfile flags. Quiet builds and `--json`
use `nix build`. Use a noninteractive command on `PATH` and redirect any
[background output](architecture.md#processes).

## Nix integration

### Overlay

Apply `nfu.lib.mkOverlay` to the package set the target uses.

```nix
nixpkgs.overlays = [
  (inputs.nfu.lib.mkOverlay {
    inherit inputs;
    lockFile = ./nfu.lock;
    target = "myhost";
  })
];
```

| Argument | Meaning |
| --- | --- |
| `inputs` | The flake's full input set. |
| `lockFile` | Path to [`nfu.lock`](#nfulock) at the repository root. Nix resolves `./nfu.lock` relative to the file that contains the expression. |
| `target` | Target name in the `nfu` output. |
| `exclude` | Optional list of forbidden overrides. An override for a listed attribute or one of its children fails evaluation. |

An override for `kdePackages.kate` preserves its siblings. Overriding both
`kdePackages` and `kdePackages.kate` is an error.

The overlay imports each fallback with the host system and the
`nixpkgs.config` settings that differ from the primary defaults, such as
`allowUnfree`. It leaves out other overlays. To read and validate a lockfile
directly, use `nfu.lib.readLock ./nfu.lock`.

### Nix module

Configure the [module](#install-with-a-nix-module) under `programs.nfu`.

| Option | Default | Meaning |
| --- | --- | --- |
| `enable` | `false` | Install the CLI and expose the module's policy to it. |
| `package` | Package from the `nfu` input | CLI package to install. |
| `applyOverlay` | `false` | Add the overlay to `nixpkgs.overlays` on NixOS or nix-darwin. |
| `lockFile`, `target` | None | Required overlay arguments when `applyOverlay` is enabled. `lockFile` is a Nix path such as `./nfu.lock` or an absolute path string, and `target` is the name of this configuration's target in the `nfu` output. |

The other options are the [policy](#policy): `inputs`, `fallback`,
`packages` and `buildCommand`. Targets are only in the `nfu` output.

On NixOS and nix-darwin, `nfu` reads only the system's `programs.nfu`.
Policy options set in a Home Manager configuration inside the system are
never read, and Home Manager warns about them.

The module and the CLI must come from the same version of `nfu`. If they
don't, run `nix flake update nfu`.

### Install with a Nix module

Add the [flake input](../README.md#2-add-the-input-module-and-targets),
import the module for your system, and set `programs.nfu.enable = true`.
The policy of that configuration then comes from the
[module options](#nix-module), so its entry in `nfu.targets` may set none.
Pass the inputs to the modules, with `specialArgs = { inherit inputs; };`
on NixOS and nix-darwin, or `extraSpecialArgs` with Home Manager.

| System | Module | Overlay |
| --- | --- | --- |
| [NixOS](../examples/nixos/flake.nix) | `inputs.nfu.nixosModules.default` | `applyOverlay` or `nixpkgs.overlays` |
| nix-darwin | `inputs.nfu.darwinModules.default` | `applyOverlay` or `nixpkgs.overlays` |
| [Home Manager](../examples/home-manager/flake.nix) | `inputs.nfu.homeManagerModules.default` | The `pkgs` passed to `homeManagerConfiguration` |

On NixOS or nix-darwin, the module can apply the overlay.

```nix
programs.nfu = {
  enable = true;
  applyOverlay = true;
  lockFile = ./nfu.lock;
  target = "myhost";
};
```

### Standalone flakes

For a flake without a host, name the output and the package set.

```bash
nfu init --attr packages.x86_64-linux.default --pkgs-attr packages.x86_64-linux
```

Add the printed entry to `nfu.targets`, apply the [overlay](#overlay) where
you import `nixpkgs`, expose the packages in that set, and list them in
`packages.include`. See the [minimal example](../examples/minimal/flake.nix).

To build without managing packages, omit `--pkgs-attr` and the overlay.
The empty package list warning is expected.

Run `git add flake.nix nfu.lock`, then follow the
[usual workflow](../README.md#everyday-use).

#### Flakes with a channel entry point

To support both `nix-build` and flake builds, let `default.nix` accept a
package set and default to the channel.

```nix
# default.nix
{ pkgs ? import <nixpkgs> { } }:
pkgs.hello
```

In `flake.nix`, pass the package set with the overlay to `default.nix`.
Expose `hello` alongside the default output so `nfu` can check it by name.

```nix
packages.${system} = {
  default = import ./default.nix { inherit pkgs; };
  inherit (pkgs) hello;
};
```

`nix-build` uses the channel. Flake builds use the lockfiles. `nfu` leaves
`nix-channel` unchanged.

## Files

### nfu.lock

`nfu.lock` stores the fallback chosen for each package by target. It is
always at the repository root. See
examples of [input](../tests/fixtures/lock-v1/valid/input-minimal.json),
[release](../tests/fixtures/lock-v1/valid/release-target.json), and
[last-known-good](../tests/fixtures/lock-v1/valid/lkg-github.json) overrides.

| Object | Keys |
| --- | --- |
| Root | `version` (always `1`) and `targets` |
| `targets.NAME` | `overrides`, keyed by package attribute, and `primary` |
| `targets.NAME.primary` | The [primary input](#policy) of the target when its overrides were chosen. A non-empty string. |
| Every override | `source`, `reason` (`cache-miss` or `eval-failure`), and `detail`, a short explanation |
| `source = "input"` | `input` names a flake input. |
| `source = "release"` or `"last-known-good"` | `locked` identifies the pinned source. |
| `locked` | The strings `type`, `owner`, `repo`, `rev`, `narHash`, `url`, `host`, `dir`, `ref`, `path`, and the booleans `submodules`, `lfs`, `exportIgnore`, `shallow`, `allRefs` of Git sources |

`update` takes `primary` from the policy in effect for the target, including
what the [Nix module](#nix-module) sets, and leaves out targets without
overrides.

```json
{
  "targets": {
    "myhost": {
      "overrides": {
        "hello": {
          "detail": "nixpkgs requires local build (hello-2.12.2)",
          "input": "nixpkgs-stable",
          "reason": "cache-miss",
          "source": "input"
        }
      },
      "primary": "nixpkgs"
    }
  },
  "version": 1
}
```

Every `locked` source needs `type`, `narHash`, and the fetcher's required
fields. Releases also need `rev`. `detail` excludes raw Nix output.

The smallest valid lockfile is `{"targets": {}, "version": 1}`. A missing or
unknown key invalidates the entire file, also in inactive targets. See
[invalid examples](../tests/fixtures/lock-v1/invalid).

### Local state

In a standard checkout, `nfu` keeps these files under `.git/nfu/`.
Linked worktrees share the entries marked **Repository**.

| File | Scope | Contents |
| --- | --- | --- |
| `history.jsonl` | Repository | Successful builds and package sources. |
| `last-failure.log` | Repository | [Diagnostic log](#troubleshooting) for the last failure. |
| `release-cache.json` | Repository | Cached release metadata. |
| `run.lock` | Repository | Exclusive lock for commands that write state. |
| `worktrees/` | Repository | One file for each [temporary worktree](architecture.md#transactions), with its path. |
| `preview.json` | Checkout | [Saved preview](#preview-an-update). |
| `last-update.json` | Checkout | [Reusable package checks](architecture.md#reused-results). |

Without `history.jsonl`, a complete lock pair appears as `pending` and
`last_known_good` has no source to try. Run `nfu build` to record a build.

## Troubleshooting

Run `nfu status -v` to inspect overrides and locate the last failure log.
Save any diagnostics you need before a successful update or build clears
the log.

| Problem | Action |
| --- | --- |
| No managed packages | Check the [discovery mode](#managed-packages) and target, or list packages in `include`. |
| `nfu` can't verify an override | Check the [overlay](#overlay)'s `lockFile` and `target`. Confirm the target uses that package set. |
| New input in `flake.nix` | Follow the [new input workflow](#nixos-commands). |
| A cached binary disappeared | Run `nfu update --locked -v` to reconsider fallbacks with the current pins. |
| Temporary build failure | Retry [`nfu build`](#nfu-build). |
| `git worktree list` shows an `nfu-worktree-*` directory with no run active | The next `update` or `build` removes those that it has on record. Check any other one and remove it with `git worktree remove`. |
| Uncommitted changes in a local input prevent locking | Commit the changes in that input's repository or select other inputs with `--input`. |
| Nix can't fetch a private input | Configure `ssh-agent`, a Git credential helper, or Nix `access-tokens`. `nfu` can't prompt for credentials, and doesn't use a fallback instead. |
| `inputs.self.submodules = true` | The [temporary worktree](architecture.md#transactions) omits submodules. Flakes that require them are unsupported. |
| An interruption during a lockfile write | Inspect both files with `git diff HEAD` before retrying. |
| Unreadable lines in `history.jsonl` | `nfu` skips those builds. Inspect the reported lines and restore them from a backup if available. |

### The lock doesn't match this version of nfu

Check that the installed CLI and the flake's `nfu` input support the
same format. Update the input with `nix flake update nfu` if needed.

If the file is still incompatible, **recreating it removes all overrides**.
From the repository root, back up the file and recalculate the overrides
using your current pins.

```bash
backup="$(mktemp)" && cp nfu.lock "$backup" &&
  echo '{"targets":{},"version":1}' > nfu.lock
nfu update --locked
git diff HEAD -- flake.lock nfu.lock
```

Review the new overrides and run `nfu build` to validate the result. The
original file is available at `$backup` in the current shell.
