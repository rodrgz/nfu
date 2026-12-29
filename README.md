# nfu — Nix Flake Updater

**Transactional Nix flake updates with binary-cache checks, per-package fallbacks, and automatic override cleanup.**

Each update starts with the new primary revision in an isolated Git worktree. When a package needs a local build, you can ask `nfu` to look for an earlier publication with all runtime dependencies available remotely, even on the first update. Add this table to `nfu.toml` to try the archive before local history and skip the secondary input.

```toml
[fallback]
order = ["primary", "cache:https://cache.nixos.org", "last_known_good"]
```

The search checks up to ten earlier publications of the same official channel. It runs only when you include a cache step. A successful update records the selected source in `nfu.lock`. When the primary recovers, the next update removes the override. See [fallback order](docs/reference.md#inputs-and-fallback-order).

## Guarantees

- **Review before building.** `nfu update` prepares the lock pair. After reviewing `git diff`, run `nfu build` to validate those exact locks. Commit and activate when ready.
- **Isolated preparation and validation.** Both stages mirror your tracked and staged edits into a temporary Git worktree, matching how Nix evaluates a Git flake. Preparation can fetch input sources and check cache metadata. Nix may also fetch or build dependencies during evaluation through import from derivation (IFD), even with `--dry-run`. Build realizes the target and any explicitly managed packages.
- **Paired lockfiles.** Before writing, `nfu` rechecks HEAD and both locks for concurrent edits. If the second write fails, it tries to restore the first file and reports any recovery failure.
- **Per-package history.** A successful secondary build preserves the last working primary revision for that package and target.
- **Reproducible builds.** Commit `flake.lock` and `nfu.lock` together. Anyone who clones your flake can build it with standard Nix commands without installing the CLI.

## Getting started

Start in a clean Git repository with an existing flake and `flake.lock`. The example uses a NixOS host named `myhost` and a primary input named `nixpkgs`. Substitute your own names throughout.

### 1. Initialize the repository

```bash
nix run github:rodrgz/nfu -- init --target myhost
```

Check the target and input names in `nfu.toml`. The default mode for system and Home Manager targets (`packages.mode = "auto"`) discovers independent user applications configured via Home Manager (requiring `home-manager.useGlobalPkgs = true` when embedded in NixOS or nix-darwin). On NixOS or nix-darwin hosts without Home Manager, or to choose packages yourself, pass `--mode explicit` during initialization and fill in `packages.include` before updating.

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

### 4. Prepare, review and build

```bash
nfu update
git diff
nfu build --out-link result
```

Use `nfu update --dry-run` to save a preview and inspect the report before writing either lock. A subsequent update with the same inputs and base reuses that candidate. Use `nfu update --locked` to recalculate fallbacks while preserving the current input pins.

`nfu build` reports store paths. With `--out-link result` it also publishes the NixOS output link. Commit both locks when ready and activate the system separately.

```bash
sudo nixos-rebuild switch --flake .#myhost
```

For a standalone application flake, use `nfu init --attr packages.x86_64-linux.default` and the same prepare and build sequence. See the [standalone and channel-based examples](docs/reference.md#standalone-application-flakes).

## Commands

Use `nix run github:rodrgz/nfu -- COMMAND` or [install the CLI with a Nix module](docs/reference.md#nix-modules).

| Command | Purpose |
| --- | --- |
| `nfu init` | Create `nfu.toml` and `nfu.lock` and print integration instructions. |
| `nfu update` | Prepare the lock pair. Add `--dry-run` for a reusable preview or `--locked` to keep the pins. |
| `nfu build` | Validate the checkout's lock pair, report realized paths, and record the build in local history. |
| `nfu status` | Show current pair validation, the last successful build, active overrides, and recent failure details. |
| `nfu rollback` | Restore both locks in the working tree by default, or select one input with `--input NAME`. |

**Review `git diff` before running `rollback`.** It discards uncommitted lockfile edits against `HEAD` first, or restores the state prior to the last lock-modifying commit when both locks are clean. It never creates a commit.

See the [configuration reference](docs/reference.md#configuration) for fallback order, multiple hosts, and package policies. See [flags and automation](docs/reference.md#flags-and-automation) and [recovery](docs/reference.md#recovery) for Git behavior and scripting.

## License

[MIT](./LICENSE)
