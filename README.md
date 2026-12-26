# nfu — Nix Flake Updater

**Transactional Nix flake updates with binary-cache checks, per-package fallbacks, and automatic override cleanup.**

Each update starts with the new primary revision in an isolated Git worktree. When a package needs a local build, you can ask `nfu` to look for an earlier publication with all runtime dependencies available remotely, even on the first update. Add this table to `nfu.toml` to try the archive before local history and skip the secondary input.

```toml
[fallback]
order = ["primary", "cache:https://cache.nixos.org", "last_known_good"]
```

The search checks up to ten earlier publications of the same official channel. It runs only when you include a cache step. A successful update records the selected source in `nfu.lock`. When the primary recovers, the next validated update removes the override. See [fallback order and migration](docs/reference.md#inputs-and-fallback-order).

## Guarantees

- **Manual activation.** You decide when to switch to the new configuration.
- **Isolated validation.** `nfu` runs checks and builds in a temporary Git worktree. Network errors and local module syntax errors stop the update before it replaces your locks.
- **Paired lockfiles.** Before writing, `nfu` rechecks HEAD, the Git index, and both locks. If the second write fails, it tries to restore the first file and reports any recovery failure.
- **Per-package history.** A successful secondary build preserves the last working primary revision for that package and target.
- **Reproducible builds.** Commit `flake.lock` and `nfu.lock` together. Anyone who clones your flake can build it with standard Nix commands without installing the CLI.

## Getting started

Start in a clean Git repository with an existing flake and `flake.lock`. The example uses a NixOS host named `myhost` and a primary input named `nixpkgs`. Substitute your own names throughout.

### 1. Initialize the repository

```bash
nix run github:rodrgz/nfu -- init --target myhost
```

Check the target and input names in `nfu.toml`. The default mode discovers applications automatically. To choose packages yourself, use `--mode explicit` during initialization and fill in `packages.include` before planning.

### 2. Apply the overlay

Add the input alongside your existing inputs in `flake.nix`. The overlay reads the package overrides from `nfu.lock`.

```nix
inputs.nfu = {
  url = "github:rodrgz/nfu";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

Bind the full set of inputs with `@inputs` and add the overlay to your existing host's modules. Keep your other inputs and modules in place.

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
            target = "myhost"; # Matches [targets.myhost] in nfu.toml
          })
        ];
      }
    ];
  };
};
```

See the [NixOS](examples/nixos/flake.nix) and [standalone Home Manager](examples/home-manager/flake.nix) examples. For nix-darwin, add the same overlay to `nixpkgs.overlays` in a Darwin module.

### 3. Commit the setup

Git flakes ignore untracked files. Stage the generated files before locking the new input.

```bash
git add nfu.toml nfu.lock
nix flake update nfu
nix flake check
git add flake.nix flake.lock
git commit -m "feat(flake): integrate nfu"
```

### 4. Preview and update

```bash
nix run github:rodrgz/nfu -- plan
```

Review the input changes and package fallbacks. `plan` includes local edits to tracked files and leaves both locks untouched. `update` validates committed sources with the candidate locks. Commit any edits you want it to validate first.

**By default, `update` commits changed lockfiles in a clean repository.** Use `--no-commit` to review the files yourself. It still writes the locks.

```bash
nix run github:rodrgz/nfu -- update
```

After a successful build, activate the configuration when you're ready.

```bash
sudo nixos-rebuild switch --flake .#myhost
```

## Commands

Use `nix run github:rodrgz/nfu -- COMMAND` or [install the CLI with a Nix module](docs/reference.md#nix-modules).

| Command | Purpose |
| --- | --- |
| `nfu init` | Create `nfu.toml` and `nfu.lock` and print integration instructions. |
| `nfu plan` | Preview input changes and fallbacks. |
| `nfu update` | Update inputs, check and build the target, then write the locks. |
| `nfu retry` | Validate the current `flake.lock` and tracked edits without updating inputs. |
| `nfu status` | Show the last validated build, active overrides, and recent failure details. |
| `nfu rollback` | Restore both locks by default, or select one input with `--input NAME`. |

**Review `git diff` before running `rollback`.** It discards unstaged lockfile edits first. Use `nfu rollback --to-validated` to print recovery commands without changing your working tree.

See the [configuration reference](docs/reference.md#configuration) for fallback order, multiple hosts, and package policies. See [flags and automation](docs/reference.md#flags-and-automation) and [recovery](docs/reference.md#recovery) for Git behavior and scripting.

## License

[MIT](LICENSE)
