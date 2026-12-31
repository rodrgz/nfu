# nfu reference

Every command, setting, and file of `nfu`. To set it up, start with the
[README](../README.md#getting-started). To see it work first, try the
[tutorial](tutorial.md).

- [Terms](#terms)
- [Commands](#commands): [init](#nfu-init), [update](#nfu-update),
  [build](#nfu-build), [status](#nfu-status), [rollback](#nfu-rollback),
  [JSON output](#json-output), [exit codes](#exit-codes)
- [Configuration](#configuration): [settings](#settings), [targets](#targets),
  [managed packages](#managed-packages), [fallback order](#fallback-order),
  [overlay](#overlay), [Nix module](#nix-module),
  [build command](#build-command)
- [Guides](#guides): [install with a Nix module](#install-with-a-nix-module),
  [several hosts](#several-hosts), [standalone flakes](#standalone-flakes),
  [flakes with a channel entry point](#flakes-with-a-channel-entry-point),
  [NixOS commands](#nixos-commands)
- [Files](#files): [nfu.lock](#nfulock), [local state](#local-state)
- [Troubleshooting](#troubleshooting)

## Terms

| Term | Meaning |
| --- | --- |
| Target | A flake output that `nfu` builds, such as a NixOS host. |
| Primary | Your main `nixpkgs` input, or a package as that input provides it. |
| Managed package | A package that `nfu` checks. Nix handles all others as usual. |
| Fallback | Another `nixpkgs` revision that a managed package can come from. |
| Override | The fallback chosen for a package, as recorded in `nfu.lock`. |
| Release | An earlier revision that NixOS published on the primary channel. |
| Lock pair | `flake.lock` and `nfu.lock`, which you commit together. Some messages call `nfu.lock` the override lock. |
| Validated | Built successfully by `nfu build` in this repository. |

## Commands

Run `nfu` in a Git repository with `flake.nix` at its root. From anywhere else,
set `FLAKE` to the path of the repository. The repository you are in takes
precedence.

| Command | Effect |
| --- | --- |
| [`nfu init`](#nfu-init) | Create `nfu.toml` and `nfu.lock`. |
| [`nfu update`](#nfu-update) | Prepare new pins and overrides for review. |
| [`nfu build`](#nfu-build) | Build the current lock pair and record the success. |
| [`nfu status`](#nfu-status) | Show the lock pair, the overrides, and the last failure. |
| [`nfu rollback`](#nfu-rollback) | Restore the locks from Git. |

`update` and `build` need at least one commit. They see the files that Git
tracks, as they are on disk, so run `git add` on new files first. No command
commits, activates a system, or changes the Git index.

These options work with every command.

| Option | Effect |
| --- | --- |
| `--json` | Print [one JSON object](#json-output) on stdout. |
| `-v`, `--verbose` | Show decisions, timings, and rejected fallbacks. `nfu build` also shows the output of the build. |
| `-h`, `--help` | Show the help. `nfu --version` shows the version. |

### `nfu init`

```bash
nfu init --target myhost --mode explicit
```

Creates `nfu.toml`, and an empty `nfu.lock` if there is none, and prints the
next steps. It stops if `nfu.toml` exists.

| Option | Effect |
| --- | --- |
| `--target NAME` | The host or home to manage. Without it, `nfu` takes the first one in `nixosConfigurations`, `darwinConfigurations`, or `homeConfigurations`. |
| `--mode MODE` | `auto` (the default) or `explicit`, the way to [choose packages](#managed-packages). With `--attr`, it is always `explicit`. |
| `--attr ATTR` | Manage this output of a [standalone flake](#standalone-flakes) instead of a host. The target is called `default`, unless you name it with `--target`. |
| `--pkgs-attr ATTR` | The package set to check packages in. Requires `--attr`. |
| `--validate-baseline` | Also run a build, to have a validated revision to fall back to. Skipped without a commit or a `flake.lock`. |
| `--force` | **Overwrite `nfu.toml` and `nfu.lock`**, with any overrides. |

Check the target and the inputs in `nfu.toml`:

- The primary input is `nixpkgs`, or else the first one with `nixpkgs` in its
  name. An input called `nixpkgs-stable`, `stable`, or `secondary` becomes the
  secondary one.
- If `init` can't discover the targets, it warns and assumes
  `nixosConfigurations.NAME`. Without `--target`, the name is `default`.

### `nfu update`

```bash
nfu update
git diff HEAD -- flake.lock nfu.lock
```

Refreshes the flake inputs, checks the managed packages of every target, and
writes both locks. If a target fails or a package has no acceptable source, it
writes neither.

| Option | Effect |
| --- | --- |
| `--target NAME` | Check only this target and keep the overrides of the others. |
| `--input NAME` | Refresh only this input. Repeat it for more inputs. |
| `--locked` | Keep the current `flake.lock` and only choose the overrides again. Not with `--input`. |
| `--dry-run` | Save a preview and leave both locks alone. |

Uncommitted lock changes are kept, so you can update one input after another. If
`nfu` creates your first `flake.lock`, run `git add flake.lock` to see it in the
diff.

The report shows what changed for each package.

| Label | Meaning |
| --- | --- |
| `[opened]` | The package now comes from a fallback. |
| `[kept]` | It has the same override as before. |
| `[switched]` | It moved to another fallback. |
| `[removed]` | It has no override anymore. The report says why. |

`Pending build validation` lists the packages that `nfu build` will compile,
because the policy allows it.

To apply a preview, run the same command without `--dry-run`. `nfu` then skips
the queries to upstream and to the caches. If the options, `HEAD`, a lock, a
tracked file, the history, or the Nix settings changed since, it starts over.
For a fresh preview, run the dry run again.

**Even a dry run can download or build something**, because Nix may need it to
evaluate the flake, as with import from derivation.

### `nfu build`

```bash
nfu build --out-link result
```

Builds one target with the locks on disk and records the success. It never
refreshes an input or chooses another fallback, and a failure leaves the locks
in place.

| Option | Effect |
| --- | --- |
| `--target NAME` | The target to build. Required if `nfu.toml` has several. |
| `--out-link PATH` | Link the output, relative to the root of the repository. Other outputs get links such as `result-dev`. |

Without `--out-link`, `nfu` prints the store paths and leaves an existing
`result` alone. It never replaces a regular file.

Before the target, `nfu build` does the following:

1. Check that `flake.lock` matches the inputs in `flake.nix`, and that the
   target uses the overrides.
2. Download the managed packages that need a binary, and build the others in
   `include`, even if the target doesn't use them.
3. Run `nix flake check`, unless the target sets `checks = false`.

### `nfu status`

Shows one target: its lock pair, its last successful build, its overrides, and
the log of the last failure. `-v` adds details about each override. With several
targets, pass `--target NAME`.

| Lock pair | Meaning |
| --- | --- |
| `missing` | One of the locks doesn't exist. |
| `pending` | This target has no recorded build with this lock pair. |
| `source-changed` | It was built with this lock pair, but a tracked file changed since. |
| `validated` | It was built with this lock pair and these tracked files. |

Every tracked file counts, including `nfu.toml`. Untracked files, submodules,
and the overrides of other targets don't. Builds are recorded locally, so a new
clone starts as `pending`.

### `nfu rollback`

**Discards uncommitted changes to the locks.** Look at them first.

```bash
git diff HEAD -- flake.lock nfu.lock
nfu rollback
```

Restores both locks in the working tree, without network access. With
`--input NAME`, it restores one input and what that input depends on.

| Locks | `nfu rollback` | `nfu rollback --input NAME` |
| --- | --- | --- |
| With uncommitted changes | Go back to `HEAD`. | Go back to `HEAD` if the input or `nfu.lock` changed. If not, do as below. |
| Without | Go back to before the last commit that changed either lock. | Go back to before the last commit that changed the input. |

- With `--input`, `nfu.lock` is restored too if the input is the primary or the
  secondary one, or if an override uses that input or a pinned revision.
- The index stays as it is. If you had staged a lock, run `git add` on it again.
- To restore a deleted `flake.lock`, leave out `--input`.
- The commit has to contain a `flake.lock`. If it has no `nfu.lock`, you get an
  empty one. If this version can't read its `nfu.lock`, `rollback` changes
  nothing and prints a command that restores only `flake.lock`.

Review the result and run `nfu build` before you activate it.

### JSON output

With `--json`, a command prints one object on stdout and no progress.

| Command | Fields |
| --- | --- |
| `init` | `target`, `type`, `attr`, `primaryInput`, `secondaryInput`, `createdLock`, `baselineValidated`, `discoveryWarning` |
| `update` | `action`, `phase` (`preview` or `prepared`), `inputDiffs`, `flakeLockChanged`, `nfuLockChanged`, `previewReused`, `notes`, `targets` |
| `update`, in `targets.NAME` | `transitions`, `activeOverrides`, `plannedLocalBuilds`, `notes` |
| `build` | `action`, `phase` (`validated`), `target`, `outPaths`, `outLinks` |
| `status` | `target`, `lockPairStatus`, `lockPresent` (for `nfu.lock`), `lastSuccessfulBuild`, `overrides`, `activeCount`, `lastFailureLog` |
| `rollback` | `mode` (`uncommitted`, `previous-lock`, or `noop`), `message` |

```bash
nfu update --dry-run --json | jq '.targets.myhost.activeOverrides'
nfu status --json | jq -e '.lockPairStatus == "validated"'
```

A command that fails prints this object, and the message on stderr. `logPath` is
`null` if there is no log. Usage errors are only text.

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

| Code | `kind` | Meaning |
| --- | --- | --- |
| `0` | | Success. `nfu status` returns `0` in every state. |
| `1` | `failure` | Any other error, such as an invalid setting or lock, a failed build, or another `nfu` that is still running. |
| `2` | | Invalid options or arguments. |
| `3` | `network` | The network or a binary cache gave no answer. |
| `3` | `machine` | A program, the disk, or the Nix daemon failed. |
| `4` | `no-acceptable-source` | A package has no source that the policy accepts. |
| `129`, `130`, `143` | `interrupted` | `SIGHUP`, `SIGINT` (Ctrl-C), or `SIGTERM` stopped the run. |

After a `3`, nothing was decided about your packages, so try again once the
problem is gone. After a `4`, you have to decide: allow a local build, add a
fallback, or wait for the cache.

## Configuration

`nfu.toml`, at the root of the repository, defines the targets and the policy.
You can also set the policy in the [Nix module](#nix-module).

```toml
version = 1

[inputs]
primary = "nixpkgs"

[targets.myhost]
type = "nixos"
attr = "nixosConfigurations.myhost"

[fallback]
order = ["primary", "cache:https://cache.nixos.org", "last_known_good"]

[packages]
mode = "explicit"
include = ["chromium"]
```

Put top-level keys before the first table. Unknown keys are errors.

### Settings

| Key | Default | Meaning |
| --- | --- | --- |
| `version` | `1` | The version of the format. |
| `lock_file` | `"nfu.lock"` | The path of `nfu.lock`, relative to the root. If you change it, change the `lockFile` of the [overlay](#overlay) too. |
| `build_command` | `nix build` | The [command](#build-command) that `nfu build -v` runs. |
| `inputs.primary` | `"nixpkgs"` | The flake input that packages normally come from. |
| `inputs.secondary` | none | A second `nixpkgs` input to fall back to. `""` also means none. |
| `targets.NAME` | required | The [targets](#targets), at least one. |
| `fallback.enable` | `true` | With `false`, `nfu` clears the overrides and accepts local builds. |
| `fallback.order` | see [below](#fallback-order) | Where to look for a package. |
| `packages.mode` | `"explicit"` | How to [choose packages](#managed-packages). `nfu init` writes `"auto"` for hosts and homes. |
| `packages.include` | `[]` | Packages to manage. |
| `packages.exclude` | `[]` | Packages that `auto` should leave out. |
| `packages.policy.NAME.allow_local_build` | `true` if unfree or `.fhs`, else `false` | Accept a local build of the primary package. |
| `packages.policy.NAME.check_attr` | none | Another attribute to check along with the package. |

`nfu.toml` and both locks must be regular files inside the repository. `nfu`
doesn't follow symbolic links.

### Targets

```toml
[targets."user@host"]
type = "home-manager"
attr = "homeConfigurations.\"user@host\""
checks = false
```

| Key | Default | Meaning |
| --- | --- | --- |
| `type` | required | One of the types below. |
| `attr` | required | The flake output, without `.#`. |
| `pkgs_attr` | `ATTR.pkgs` | The package set to check packages in. A `flake-attr` target has no default. |
| `checks` | `true` | Run `nix flake check` in `nfu build`. |

| `type` | Example of `attr` | What `nfu build` builds |
| --- | --- | --- |
| `nixos` | `nixosConfigurations.myhost` | `ATTR.config.system.build.toplevel` |
| `darwin` | `darwinConfigurations.mac` | `ATTR.system` |
| `home-manager` | `homeConfigurations."user@host"` | `ATTR.activationPackage` |
| `flake-attr` | `packages.x86_64-linux.default` | `ATTR` |

### Managed packages

With `mode = "explicit"`, `nfu` manages the packages in `include`. Write a
nested package as `"kdePackages.kate"`.

With `mode = "auto"`, it also finds the applications in the `home.packages` and
the enabled programs of Home Manager. `exclude` leaves some of them out, unless
they are in `include`. This needs standalone Home Manager, or
`home-manager.useGlobalPkgs = true` inside NixOS or nix-darwin.

`auto` misses the following packages. List them in `include`.

- Packages in `environment.systemPackages`.
- Packages from another `pkgs` than the argument of the module, such as one in
  a `let` of `flake.nix`.
- Some customized packages.

`auto` also stops if it can't tell which package has an error, such as a type
error or a package that `nixpkgs` removed. Fix the package, or list your
packages with `mode = "explicit"`, so that `nfu` can look for a fallback.

A managed package needs a binary, unless you allow a local build:

```toml
[packages.policy.vscode]
allow_local_build = false
check_attr = "vscode.fhs"
```

- `allow_local_build = true` accepts a local build right away, before any
  fallback. That is the default for unfree packages and detected `.fhs`
  variants. To compile only as a last resort, set it to `false` and end the
  `order` with `build`.
- `check_attr` checks a second attribute, such as a variant of the package.

A policy alone doesn't make a package managed.

### Fallback order

For each package, `nfu` goes through `fallback.order` and takes the first step
that works. The list replaces the default. It must start with `primary` and
can't repeat a step.

| Step | Source |
| --- | --- |
| `primary` | The primary input. |
| `cache:URL` | Up to ten [earlier releases](#earlier-releases), newest first. |
| `last_known_good` | The primary or release revision of the last validated build of this package, for the same target and input. |
| `secondary` | The secondary input, if there is one. |
| `build` | The primary input, compiled by `nfu build`. |

`nfu init` writes `primary`, `cache:https://cache.nixos.org`, `last_known_good`,
and, if it finds a second input, `secondary`. If you add a second input later,
add the step too. Without an `order`, `nfu` uses the same list without the
`cache:` step.

A step fails if the package has no binary, or doesn't evaluate there, for
example because it is marked as broken. Only `build` accepts a local build, and
`primary` if the policy allows it. `primary` also accepts packages that Nix
always builds locally, with `preferLocalBuild = true` or
`allowSubstitutes = false`.

An error that says nothing about the package stops the update instead, so that
it doesn't record a fallback for the wrong reason. Examples are a cache that
doesn't answer, a full disk, and an error in one of your modules.

**An override also affects the packages that depend on it.** Nix builds them
with the fallback, and no cache may have that combination. If another managed
package would have to compile because of this, `nfu update` fails and names
both. Allow a local build of that package, or stop managing one of the two.
Packages that you don't manage aren't checked.

#### Earlier releases

A `cache:URL` step takes the newest of these releases whose binaries are all on
that cache, including the runtime dependencies. It works from the first update
on. To try several caches, add a step for each.

- The primary input has to follow an official channel, such as
  `github:NixOS/nixpkgs/nixos-unstable`. `nfu` skips the step for a fork,
  another branch, or a revision that isn't in the list of releases.
- The step doesn't change the settings of Nix. A cache that isn't one of your
  substituters can't provide the package.
- `nfu` reads the list of releases from the public `nix-releases` bucket, with
  `curl`.
- Reports leave out credentials and query parameters of a URL.

### Overlay

`nfu.lib.mkOverlay` applies the overrides. Add it to the package set that the
target uses.

| Argument | Meaning |
| --- | --- |
| `inputs` | All inputs of the flake. |
| `lockFile` | The path of `nfu.lock`, relative to the Nix file. |
| `target` | The name of the target in `nfu.toml`. |
| `exclude` | Optional. Packages that must not have an override. The evaluation fails if one does. |

- An override such as `kdePackages.kate` replaces only that package in the set.
  Overrides of both `kdePackages` and `kdePackages.kate` are an error.
- A fallback gets the settings that you made in `nixpkgs.config`, such as
  `allowUnfree`. It doesn't get a setting that equals the default of your
  primary `nixpkgs`, nor your other overlays.

`nfu.lib.readLock` reads and checks an `nfu.lock`. `nfu.lib` has nothing else.

### Nix module

The [module](#install-with-a-nix-module) installs `nfu` and can hold the policy.

| Option in `programs.nfu` | Default | Meaning |
| --- | --- | --- |
| `enable` | `false` | Install `nfu` and use the options below. |
| `package` | from the `nfu` input | The package to install. |
| `applyOverlay` | `false` | Add the overlay to `nixpkgs.overlays`. Not in Home Manager. |
| `lockFile`, `target` | none | The arguments of that overlay. Not in Home Manager. |

The other options are the [settings](#settings) in camel case, such as
`buildCommand`, `fallback.order`, and `packages.policy.NAME.allowLocalBuild`.
You can only set `version`, `lock_file`, and the targets in `nfu.toml`.

An option that you set wins over `nfu.toml`, even if it is an empty list or
`null`. Lists aren't merged. If either side sets `fallback.enable` to `false`,
fallbacks are off.

### Build command

`build_command` replaces `nix build` when `nfu build -v` builds the target, for
example to show the progress with `nom`. Without `-v`, or with `--json`, `nfu`
uses `nix build`.

```toml
build_command = "nom"
```

To pass options, use a list. `nfu` replaces `{target}` with what to build, and
controls the output link and the lock flags itself.

```toml
build_command = ["nom", "build", "-L", "{target}"]
```

The command has to be on your `PATH`, and it can't ask for input. If it leaves
processes in the background, redirect their output. `nfu` waits five seconds for
it, and then stops them.

## Guides

### Install with a Nix module

| System | Module | Where the overlay goes |
| --- | --- | --- |
| [NixOS](../examples/nixos/flake.nix) | `inputs.nfu.nixosModules.default` | `nixpkgs.overlays`, or `applyOverlay = true` |
| nix-darwin | `inputs.nfu.darwinModules.default` | `nixpkgs.overlays`, or `applyOverlay = true` |
| [Home Manager](../examples/home-manager/flake.nix) | `inputs.nfu.homeManagerModules.default` | The `pkgs` that you pass to `homeManagerConfiguration` |

If you only want the command, import the module and set
`programs.nfu.enable = true`.

On NixOS and nix-darwin, the module can also add the overlay. Pass the inputs in
`specialArgs`, and remove the overlay that you added by hand, if any.

```nix
nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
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
      };
    }
  ];
};
```

### Several hosts

Add a `[targets.NAME]` table and an overlay for each host. All hosts share
`flake.lock`, so update them together and build them one by one.

```bash
nfu update
git diff HEAD -- flake.lock nfu.lock
nfu build --target desktop
nfu build --target laptop
```

- If one target fails, `nfu update` writes nothing and names it.
- `nfu update --target NAME` checks one host. If it changes `flake.lock`, a note
  lists the hosts that weren't checked with the new pins.
- Without `--target`, `nfu update` also removes the overrides of targets that
  `nfu.toml` no longer has.
- A new override for one host leaves the others validated. A change to
  `flake.lock` or to any other tracked file doesn't.

### Standalone flakes

For a flake that has no host, such as an application, name the output to build.

```bash
nfu init --attr packages.x86_64-linux.default
git add nfu.toml nfu.lock
nfu update
git diff HEAD -- flake.lock nfu.lock
nfu build
```

This works without an overlay, but only updates and builds the flake. `nfu`
warns that it manages no packages. To manage some:

1. Run `nfu init` with `--pkgs-attr packages.x86_64-linux` too.
2. Add the overlay where the flake imports `nixpkgs`.
3. Expose the packages in that set, and list them in `packages.include`.

The [minimal example](../examples/minimal) has all of this. To start from it,
run `nix flake init -t github:rodrgz/nfu` in an empty repository.

### Flakes with a channel entry point

To support users of channels too, let `default.nix` take a package set.

```nix
# default.nix
{ pkgs ? import <nixpkgs> { } }:
pkgs.hello
```

In `flake.nix`, pass it the `pkgs` with the overlay.

```nix
packages.${system} = {
  default = import ./default.nix { inherit pkgs; };
  inherit (pkgs) hello;
};
```

`nix-build` then uses the channel, and flake builds use the locks. `nfu` never
changes `nix-channel`. Exposing `hello` lets `nfu` manage it by name.

### NixOS commands

| Task | Without `nfu` | With `nfu` |
| --- | --- | --- |
| Update all inputs | `nix flake update` | `nfu update` |
| Lock a new input | `nix flake lock` | `nix flake lock`, then `nfu update --locked` |
| Review | `git diff HEAD` | `git diff HEAD` |
| Build | `nixos-rebuild build --flake .#myhost` | `nfu build --out-link result` |
| Activate | `sudo nixos-rebuild switch --flake .#myhost` | The same command, after `nfu build` |

## Files

### nfu.lock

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

| Object | Keys |
| --- | --- |
| Root | `version` (always `1`), `targets` |
| `targets.NAME` | `overrides` |
| Every override | `source`, `reason` (`cache-miss` or `eval-failure`), and an optional `detail` |
| With `source = "input"` | `input`, the name of a flake input |
| With `source = "release"` or `"last-known-good"` | `locked`, the pinned revision |
| `locked` | `type`, `owner`, `repo`, `rev`, `narHash`, `url`, `host`, `dir`, `ref`, `path` |

`locked` needs `type`, `narHash`, and what the fetcher of that type needs. A
release also needs `rev`. Because the revision is in the lock, others can
evaluate it without your history. `detail` never holds output from Nix.

The smallest valid lock is `{"version": 1}`. The CLI and the overlay reject
unknown keys, also in targets that you aren't using. There are
[examples of valid and invalid locks](../tests/fixtures/lock-v1).

### Local state

`nfu` keeps its own files in `.git/nfu/`. You can't commit them, and `nfu` works
without them. Linked worktrees share the files of the repository.

| File | Belongs to | Contents |
| --- | --- | --- |
| `history.jsonl` | Repository | The successful builds and the sources of their packages. |
| `last-failure.log` | Repository | Details of the last failure, until an update or a build succeeds. |
| `release-cache.json` | Repository | The list of releases. |
| `run.lock` | Repository | Keeps two runs from writing at the same time. |
| `preview.json` | Checkout | The last dry run. |
| `last-update.json` | Checkout | Results that the next update can reuse. |

Without `history.jsonl`, `nfu status` shows `pending` and `last_known_good`
finds nothing, until the next `nfu build`.

## Troubleshooting

`nfu status -v` shows the overrides, and the path of the log if something
failed.

| Problem | What to do |
| --- | --- |
| No package is managed | Check the [mode](#managed-packages) and the target, or list the packages in `include`. |
| `nfu` can't verify an override | Check the `lockFile` and `target` of the [overlay](#overlay), and that the target uses that package set. |
| `flake.nix` has a new input | Run `nix flake lock`, then `nfu update --locked`. |
| A binary is gone from the cache | Run `nfu update --locked -v` to choose again. |
| A build failed for a temporary reason | Run `nfu build` again. It uses the same locks. |
| Nix can't write `flake.lock`, because a local input has uncommitted changes | Commit them there, or update the others with `--input`. |
| A private input can't be fetched | `nfu` never asks for a password. Use `ssh-agent`, a Git credential helper, or `access-tokens` in the Nix configuration. |
| The flake sets `inputs.self.submodules = true` | `nfu` doesn't support this. |
| A run was killed while it wrote the locks | Look at both with `git diff HEAD`. The next run removes temporary files. |
| A warning about lines in the history | `nfu` skips lines that it can't read, and the builds in them don't count. Delete the lines to silence it. |

### The lock doesn't match this version of nfu

`nfu` and the `nfu` input of your flake both read `nfu.lock`. If one of them
says that the file doesn't match, their versions differ or the file is older
than the current format. Update the input with `nix flake update nfu`.

If that doesn't help, recreate the lock. This drops the overrides until the
next update.

```bash
echo '{"targets":{},"version":1}' > nfu.lock && nfu update
```
