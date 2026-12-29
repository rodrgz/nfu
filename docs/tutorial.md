# Try a fallback with GNU Hello

In a temporary Git repository, you'll build GNU Hello, make its Nix expression
fail, and see `nfu` use the last successful build. Then you'll fix the
expression and watch the override disappear. You won't need to wait for a
real cache miss or change your system configuration.

## 1. Copy the example

You'll need Git with a commit identity and Nix with `nix-command` and
`flakes` enabled. Clone the repository and start a shell with the CLI on
your `PATH`. If you already have a clone, run just the last command from
its root.

```bash
git clone https://github.com/rodrgz/nfu.git
cd nfu
nix shell .
```

In the shell with `nfu`, copy the [minimal example](../examples/minimal)
into a fresh directory. Keep your terminal there for the rest of the tutorial.

```bash
demo="$(mktemp -d)"
cp examples/minimal/flake.nix examples/minimal/nfu.* "$demo/"
cd "$demo"
git init -q
```

The example targets `x86_64-linux`. On another supported system, replace
`x86_64-linux` in both `flake.nix` and `nfu.toml` with the output of
`nix eval --impure --raw --expr builtins.currentSystem`.

## 2. Record a working version

The example already contains an overlay, an empty override lock, and a
[configuration](../examples/minimal/nfu.toml) that manages `hello`. Stage
these files so Nix sees them, lock the inputs, and create the first commit.

```bash
git add flake.nix nfu.toml nfu.lock
nix flake lock
git add flake.lock
git commit -m "chore: start nfu demo"
nfu build
nfu status
```

Look for `Lock pair: validated` and `0 active overrides`. The successful build
gives `last_known_good` a working source for `hello` in this repository.

## 3. Make the primary package fail

In the **temporary copy** of `flake.nix`, insert this line immediately after
`overlays = [`, before the `nfu.lib.mkOverlay` entry.

```nix
(_final: _prev: { hello = throw "Demo failure"; })
```

This overlay breaks `hello` locally. The original package at the pinned
revision still works. Keep the input pins fixed so you can see what changes
in `nfu.lock` alone.

```bash
nfu update --locked --dry-run
git diff -- flake.lock nfu.lock
```

The preview reports `[opened] hello`, but the lock diff is empty. Apply that
preview and inspect the result.

```bash
nfu update --locked
git diff -- flake.lock nfu.lock
nfu status
```

Only `nfu.lock` changes. Look for `"source": "last-known-good"` and
`"reason": "eval-failure"`. The lock pair is now `pending`. Build it and
run the executable.

```bash
nfu build --out-link result
./result/bin/hello
nfu status
```

Look for `Hello, world!`, a `validated` pair, and one active override. The
Nix overlay imports `hello` from the recorded source, bypassing the failing
definition.

## 4. Recover the primary package

Remove just the line containing `Demo failure` from `flake.nix`. Recheck
the same input pins.

```bash
nfu update --locked
git diff -- flake.lock nfu.lock
nfu build
nfu status
```

The update reports `[removed] hello`. Both locks match the initial commit,
and the build uses the primary package again.

For your own flake, follow the [NixOS setup](../README.md#getting-started)
or the [standalone flake guide](reference.md#standalone-application-flakes).
