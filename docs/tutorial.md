# Try a fallback with GNU Hello

Break `hello` in a temporary flake, build it from a fallback, then fix
the expression and watch `nfu` remove the override.

## 1. Create the example

Check the [prerequisites](../README.md#getting-started) and make sure
Git has a commit identity. Open a shell with `nfu`.

```bash
nix shell github:rodrgz/nfu
```

Create the [example](../examples/minimal) in a temporary repository.
Stay in that directory for the rest of the tutorial.

```bash
cd "$(mktemp -d)"
git init -q
nix flake init -t github:rodrgz/nfu
```

The template targets `x86_64-linux`. If you use another supported system,
replace `x86_64-linux` everywhere in `flake.nix` with the output of
`nix eval --impure --raw --expr builtins.currentSystem`. The `nfu` output of
that file names the target, `default`, and sets its
[policy](reference.md#policy).

## 2. Record a successful build

Build `hello` once so the [configured fallback](../examples/minimal/flake.nix),
`last_known_good`, has a working revision to try.

```bash
git add flake.nix nfu.lock
nix flake lock
git add flake.lock
git commit -m "chore: start nfu demo"
nfu build
nfu status
```

Look for `Lock pair: validated` and `0 active overrides`.

## 3. Break the primary package

In `flake.nix`, insert this line immediately after `overlays = [`, before
the `nfu.lib.mkOverlay` entry.

```nix
(_final: _prev: { hello = throw "Demo failure"; })
```

Preview the override with the input revisions fixed.

```bash
nfu update --locked --dry-run
git diff -- flake.lock nfu.lock
```

The preview reports `[opened] hello`. The diff is empty.

## 4. Apply and build the fallback

```bash
nfu update --locked
git diff -- flake.lock nfu.lock
nfu status
```

Only `nfu.lock` changes. Look for `"reason": "eval-failure"` and
`"source": "last-known-good"`. The lock pair is now `pending`.

Build the target and run the executable through the `result` link.

```bash
nfu build --out-link result
./result/bin/hello
nfu status
```

The program prints `Hello, world!` because the fallback imports `hello`
without the failing overlay. Look for `Lock pair: validated` and
`1 active override`.

## 5. Restore the primary package

Remove the `Demo failure` line from `flake.nix` and recheck the same pins.

```bash
nfu update --locked
git diff -- flake.lock nfu.lock
nfu build
nfu status
```

The update reports `[removed] hello`. Both lockfiles match the initial
commit, and `nfu status` shows `0 active overrides`.

Next, [configure your own standalone flake](reference.md#standalone-flakes)
or [set up a NixOS host](../README.md#getting-started).
