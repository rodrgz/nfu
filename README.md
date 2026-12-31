# nfu — Nix Flake Updater

Update your Nix flake even when one package is missing from the binary cache.

Suppose the new `nixpkgs` revision has no binary for Chromium yet. `nfu` takes
Chromium from an earlier release that still has one, and moves the rest of your
flake forward. Once the new revision has the binary, the next `nfu update`
removes the override.

```text
Overrides:
  [opened] chromium  primary -> release (23bf3288d87f)  primary: cache miss
```

> **Status:** early development. There is no tagged release yet, and the
> formats of `nfu.toml` and `nfu.lock` can still change.

**[Try it with GNU Hello][tutorial]** · [Getting started](#getting-started) ·
[Reference][reference]

## How it works

1. **Update.** `nfu update` refreshes `flake.lock` and checks the packages you
   chose. A package that has no binary or doesn't evaluate gets an override in
   `nfu.lock`, with a source that works. If there is none, both files stay as
   they were.
2. **Review.** `git diff HEAD` shows the new pins and the overrides together.
3. **Build.** `nfu build` builds with exactly these two files, and records the
   success locally.

`nfu` never commits or activates anything. A Nix overlay reads `nfu.lock`, so
others can build your flake with the usual Nix commands, without installing
`nfu`.

## Getting started

You need Git and Nix 2.34.9 or later, with `nix-command` and `flakes` enabled.
There are packages for Linux on x86-64 and ARM64, and for macOS on ARM64. Only
x86-64 Linux is tested with a real Nix, in versions 2.34.9 and 2.36.1.

Open a shell that has `nfu`. To install it permanently, use the
[Nix module][install].

```bash
nix shell github:rodrgz/nfu
```

These steps set up a NixOS host called `myhost` whose `nixpkgs` input is called
`nixpkgs`. Use your own names. There are separate notes for
[Home Manager and nix-darwin][install] and for [other flakes][standalone].

### 1. Choose the packages

In a Git repository with `flake.nix` and `flake.lock` committed, create
`nfu.toml` and an empty `nfu.lock`.

```bash
nfu init --target myhost --mode explicit
```

In `nfu.toml`, replace `include = []` with the packages to check, such as
`include = ["chromium"]`. `nfu` doesn't install them, and it doesn't check any
others. If you use Home Manager, `nfu` can also
[find your applications][packages].

### 2. Add the overlay

In `flake.nix`, add the input.

```nix
inputs.nfu = {
  url = "github:rodrgz/nfu";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

Then bind the inputs with `@inputs` and add the overlay to the host.

```nix
outputs = { nixpkgs, ... }@inputs: {
  nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
    modules = [
      ./configuration.nix
      {
        nixpkgs.overlays = [
          (inputs.nfu.lib.mkOverlay {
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

### 3. Check and build

Nix only sees files that Git tracks, so add the new ones first. `--locked`
checks the packages without moving your current pins.

```bash
git add nfu.toml nfu.lock
nix flake lock
nfu update --locked
git diff HEAD
nfu build
nfu status
```

When `nfu status` shows `Lock pair: validated`, commit the setup.

```bash
git add flake.nix flake.lock nfu.toml nfu.lock
git commit -m "feat(flake): integrate nfu"
```

## Everyday use

```bash
nfu update
git diff HEAD -- flake.lock nfu.lock
nfu build
```

Commit both locks together. Then activate the system as usual, for example with
`sudo nixos-rebuild switch --flake .#myhost`.

| Task | Command |
| --- | --- |
| Preview an update without changing the locks | `nfu update --dry-run` |
| Update one input | `nfu update --input nixpkgs` |
| Check the packages again with the same pins | `nfu update --locked` |
| See why a package has an override | `nfu status -v` |
| [Undo the last update][rollback] | `nfu rollback` |

**`nfu rollback` discards uncommitted changes to both locks.** If there are
none, it goes back to before the last commit that changed them.

The [reference][reference] covers every command, setting, and file.

## Contributing

The [contributor guide][contributing] explains how to report a bug, run the
tests, and submit a change.

## License

[MIT][license]

[tutorial]: https://github.com/rodrgz/nfu/blob/main/docs/tutorial.md
[reference]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md
[install]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#install-with-a-nix-module
[standalone]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#standalone-flakes
[packages]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#managed-packages
[rollback]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#nfu-rollback
[contributing]: https://github.com/rodrgz/nfu/blob/main/CONTRIBUTING.md
[license]: https://github.com/rodrgz/nfu/blob/main/LICENSE
