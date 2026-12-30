# nfu — Nix Flake Updater

Update your Nix flake even when one package is missing from the binary cache.

Suppose a new `nixpkgs` revision would require compiling Chromium. You can
tell `nfu` to use a cached build of Chromium from an earlier revision while
the rest of your flake moves to the new pin. When Chromium passes the checks
again, `nfu update` removes the override.

```text
Overrides:
  [opened] chromium  primary -> release (23bf3288d87f)  primary: cache miss
```

You choose which packages to check and [which sources to try][fallbacks].
The example above uses the optional NixOS release archive. By default, `nfu`
tries the new revision, a previously validated revision from local history,
and a second input if configured.

**[Try a fallback with GNU Hello][tutorial]** · [Set up NixOS](#getting-started)
· [Reference][reference]

## How it works

1. **Prepare.** `nfu update` updates input pins in `flake.lock` and records
   per-package overrides in `nfu.lock`. It checks Nix's build plan for the
   packages you manage. If no source passes, it leaves both locks alone.
2. **Review.** Use `git diff HEAD` to inspect the pins and overrides together.
3. **Build.** `nfu build` checks and builds the exact pair on disk. It never
   refreshes inputs or picks new fallbacks. A successful build records the
   result locally. You decide when to commit and activate.

`update` and `build` use temporary Git worktrees that include your tracked
edits and staged files. Commit both locks together. The Nix overlay reads
`nfu.lock`, so others can build your flake with standard Nix commands
without the CLI or your local history.

## Getting started

You'll need Git and Nix 2.34.9 or later with `nix-command` and `flakes`
enabled. The project provides packages for x86-64 and ARM64 on Linux, and for
ARM64 on macOS. CI tests `nfu` with Nix 2.34.9 and 2.36.1 on x86-64 Linux. On macOS it
runs the test suite, which doesn't use a real Nix.

Start a shell with `nfu` on your `PATH` for the rest of this guide.

```bash
nix shell github:rodrgz/nfu
```

For a single command, try `nix run github:rodrgz/nfu -- --help`. You can
also [install the CLI with a Nix module][modules].

The steps below use an existing NixOS flake with a host called `myhost` and
an input called `nixpkgs`. Substitute your own names. For other targets, see
[Home Manager and nix-darwin][modules] or [standalone flakes][standalone].

### 1. Choose packages to manage

Start at the root of a clean Git repository with `flake.nix` and `flake.lock`
committed. Generate `nfu.toml` and `nfu.lock`.

```bash
nfu init --target myhost --mode explicit
```

In `nfu.toml`, check the detected input names. Under `[packages]`, replace
`include = []` with a list such as `include = ["chromium"]`. Listing a
package enables checks for it without installing it on your system.

To try earlier releases even before your first successful build, replace the
existing `order` under `[fallback]` with this line.

```toml
order = ["primary", "cache:https://cache.nixos.org", "last_known_good"]
```

This policy checks up to ten earlier releases of the same official channel
before trying local history. It skips any secondary input.

### 2. Add the overlay

Add the following input to `flake.nix` alongside your existing inputs.

```nix
inputs.nfu = {
  url = "github:rodrgz/nfu";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

Bind the inputs with `@inputs` and add the overlay to your host. Keep your
existing modules, system settings, and other outputs.

```nix
outputs = { nixpkgs, nfu, ... }@inputs: {
  nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
    modules = [
      ./configuration.nix
      {
        nixpkgs.overlays = [
          (nfu.lib.mkOverlay {
            inherit inputs;
            lockFile = ./nfu.lock;
            target = "myhost";
          })
        ];
      }
    ];
  };
};
```

### 3. Validate the setup

Stage the new files so Nix can see them. Lock the new input, then check the
packages against your existing pins.

```bash
git add nfu.toml nfu.lock
nix flake lock
nfu update --locked
git diff HEAD
```

If the changes look right, build the host and check the validation status.

```bash
nfu build
nfu status
```

After a successful build, look for `Lock pair: validated` and commit the setup.

```bash
git add flake.nix flake.lock nfu.toml nfu.lock
git commit -m "feat(flake): integrate nfu"
```

## Commands

For subsequent updates, prepare the locks and review the changes.

```bash
nfu update
git diff HEAD -- flake.lock nfu.lock
```

To build the reviewed pair and create a link to the output, run the following.

```bash
nfu build --out-link result
```

After the build succeeds, commit the updated locks. Activate the system
separately when you're ready.

| Task | Command |
| --- | --- |
| Preview an update without writing either lock | `nfu update --dry-run` |
| Refresh one input | `nfu update --input nixpkgs` |
| Recheck fallbacks without moving input pins | `nfu update --locked` |
| Inspect why a package uses a fallback | `nfu status -v` |
| [Restore locks in the working tree][recovery] | `nfu rollback` |

A matching update reuses a saved preview. Even a preview can fetch sources
and build dependencies needed for Nix evaluation. The cache policy applies
only to managed packages.

**Review staged and unstaged changes before rollback.** `nfu rollback`
discards uncommitted lock edits in the working tree. With clean locks, it
restores the state before the last commit that changed either lock, or,
with `--input`, before the last commit that changed that input.

## Contributing

See the [contributor guide][contributing] to report a bug, run the tests, or
submit a change.

## License

[MIT][license]

[tutorial]: https://github.com/rodrgz/nfu/blob/main/docs/tutorial.md
[reference]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md
[fallbacks]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#inputs-and-fallback-order
[modules]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#nix-modules
[standalone]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#standalone-application-flakes
[recovery]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#recovery
[contributing]: https://github.com/rodrgz/nfu/blob/main/CONTRIBUTING.md
[license]: https://github.com/rodrgz/nfu/blob/main/LICENSE
