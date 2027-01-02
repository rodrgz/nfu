# nfu — Nix Flake Updater

`nfu` updates your flake even when a package fails to evaluate or lacks a
cached binary. For example, it can use Chromium from an earlier `nixpkgs`
release while updating the rest of your flake.

```text
Overrides:
  [opened] chromium  primary -> release (23bf3288d87f)  primary: cache miss
```

Once Chromium is available again, the next update removes the override.

`flake.lock` pins the inputs. `nfu.lock` records overrides per target.
A Nix overlay applies them, so others can build your flake without
installing `nfu`.

**[Try it with GNU Hello][tutorial]** · [NixOS setup](#getting-started) ·
[Reference][reference]

> **Early development.** There are no tagged releases yet. The formats of
> `nfu.toml` and `nfu.lock` may change.

## Everyday use

Use `nfu update --dry-run` for an optional preview. When you're ready,
update the inputs, review both lockfiles, and build.

```bash
nfu update
git diff HEAD -- flake.lock nfu.lock
nfu build
```

After a successful build, commit both lockfiles together. `nfu` never
stages files, commits changes, or activates your system.

See the [command reference][commands] for selective updates, build options,
status, and rollback.

## Getting started

You need Git and Nix 2.34.9 or later with `nix-command` and `flakes` enabled.
Packages are available for `x86_64-linux`, `aarch64-linux`, and
`aarch64-darwin`. CI tests Nix 2.34.9 and 2.36.1 on `x86_64-linux`.

Start in a Git repository with `flake.nix` and `flake.lock` committed.
Open a temporary shell or [install the CLI with a Nix module][install].

```bash
nix shell github:rodrgz/nfu
```

This example uses a NixOS host named `myhost` and an input named `nixpkgs`.
For other setups, see [Home Manager and nix-darwin][install] or
[standalone flakes][standalone].

### 1. Choose packages to check

```bash
nfu init --target myhost --mode explicit
```

In the new `nfu.toml`, replace `include = []` with `include = ["chromium"]`.
`nfu` checks the listed packages without installing them. Home Manager
users can also enable [automatic discovery][packages].

If the host enables the [`nfu` module][install]
(`programs.nfu.enable = true`), set the packages and the rest of the policy
in `programs.nfu` instead. `nfu` then ignores those settings of `nfu.toml`
for the host.

### 2. Add the overlay

Add the `nfu` input to `flake.nix`.

```nix
inputs.nfu = {
  url = "github:rodrgz/nfu";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

Bind the inputs with `outputs = { nixpkgs, ... }@inputs:` and add this
module to the host's `modules` list in `flake.nix`. Match `target` to the
name in `nfu.toml`.

```nix
{
  nixpkgs.overlays = [
    (inputs.nfu.lib.mkOverlay {
      inherit inputs;
      lockFile = ./nfu.lock;
      target = "myhost";
    })
  ];
}
```

### 3. Validate the setup

Stage the new files and check the packages against your current pins.

```bash
git add nfu.toml nfu.lock
nix flake lock
nfu update --locked
git diff HEAD
```

After reviewing the diff, run `nfu build`, then `nfu status`. When you
see `Lock pair: validated`, commit `flake.nix`, `nfu.toml`, and both lockfiles.

## Contributing

See the [architecture overview][architecture] and
[contributor guide][contributing].

## License

[MIT][license]

[tutorial]: https://github.com/rodrgz/nfu/blob/main/docs/tutorial.md
[reference]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md
[install]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#install-with-a-nix-module
[standalone]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#standalone-flakes
[packages]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#managed-packages
[commands]: https://github.com/rodrgz/nfu/blob/main/docs/reference.md#commands
[architecture]: https://github.com/rodrgz/nfu/blob/main/docs/architecture.md
[contributing]: https://github.com/rodrgz/nfu/blob/main/CONTRIBUTING.md
[license]: https://github.com/rodrgz/nfu/blob/main/LICENSE
