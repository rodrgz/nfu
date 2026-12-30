# Architecture

`nfu` is a Rust command-line tool and a small Nix library. It prepares a
matching `flake.lock` and `nfu.lock` in a temporary Git worktree, and records
a validation only after the pair builds. The [reference](reference.md)
describes the behavior; this page describes how the code is organized.

## Layout

| Path | Contents |
| --- | --- |
| `src/cli` | Arguments, output, and the wiring of adapters into ports |
| `src/transaction` | One file per command, with the Git and diagnostics ports |
| `src/resolution` | The choice of a source for each package, with the Nix ports |
| `src/policy` | Settings from `nfu.toml` and the Nix modules |
| `src/lockfile` | Readers and writers of `flake.lock` and `nfu.lock` |
| `src/history` | The record of approved builds and its JSON Lines store |
| `src/shared` | Process supervision, signals, the run lock, and atomic writes |
| `src/git`, `src/nix` | Adapters that run `git` and `nix` |
| `lib` | The Nix library: the overlay, the lock reader, and package discovery |
| `modules` | The NixOS, nix-darwin, and Home Manager modules |

## Dependency direction

`transaction`, `resolution`, `policy`, `lockfile`, `history`, and `shared`
never refer to `git`, `nix`, or `cli`. They define port traits, and
`src/cli/mod.rs` passes in the adapters. A test in
`tests/integration/architecture.rs` reads the sources and fails on any such
reference.

## A run

A command that changes state first takes the run lock in the Git common
directory, then removes worktrees that interrupted runs left behind.

`update` and `build` take a snapshot of `HEAD` and both locks, create a
detached worktree, and copy the tracked edits into it. Hooks don't run there,
and submodules aren't checked out. Before writing to the checkout, `update`
verifies the snapshot and `nfu.toml`, so that a concurrent edit stops the run.
`build` doesn't: its receipt names the `flake.lock`, the target's overrides and
the tracked files of the worktree, which stay true whatever happens to the
checkout.

`update` never records a validation. `build` never refreshes inputs or picks a
new fallback. `nfu` never commits, activates a system, or changes the Git
index.

## Failures

Only an evaluation or build failure moves on to the next fallback
(`NixFailureKind::EvalOrBuildFailure`). Every other kind stops the run,
because it says nothing about the package. Messages that Nix retried are
dropped before a failure is classified.

Whether a package evaluates comes from data, not from Nix's messages.
`src/nix/inspect.nix` asks under `tryEval`, with the version and the overlay's
markers. A type error gets past `tryEval` and fails the whole evaluation, so
nfu then evaluates the package set on its own to tell whose error it is.
Explicit discovery halves its list to find the packages with such an error.

One `FailureKind` says why a run ended: `failure`, `network`, `machine`,
`no-acceptable-source` or `interrupted`. It is set where the cause is still
known, and `TransactionError` carries it to the CLI with the path of the
diagnostic log. Only `cli/failure.rs` knows exit codes, and it reports any
failure after a signal as `interrupted`. Matches on the kind have no wildcard
arm, so a new kind has to be placed.

## Processes

Each command runs in a new session with no standard input, so it can't prompt.
Its process group is killed if `nfu` stops waiting for it early. The first
signal lets the run clean up; the second kills the running command and exits.

Keep `panic = "unwind"`: guards remove the worktree and release the run lock.

## Things that are easy to miss

- `nfu.lock` v1 has two readers, `src/lockfile/nfu_lock.rs` and
  `lib/lock.nix`. They must accept and reject the same input, which the
  fixtures in `tests/fixtures/lock-v1` check for both.
- `lib/discovery.nix` is embedded in the binary, so it can't import other
  files. It takes `lib/channel-pkgs.nix`, which says how a fallback `nixpkgs`
  is imported, as an argument; `lib/overlays.nix` imports the same file.
- Nix sees only files that Git tracks. A new file outside `src/` that the code
  or its tests read also belongs in the source filter in `nix/package.nix`.
- `README.md` is the crate's documentation, so an untagged code fence becomes
  a doctest. The real-Nix script checks for text in it and in the reference.
- Cache URLs can contain secrets. Keep them in `CacheUrl`, which redacts them.

## Tests

- Unit tests sit next to the code.
- Integration tests in `tests/integration` use real `git` and a fake `nix`
  script from `harness.rs`. A new `nix` call may need support there.
- `tests/fixtures/nix-output` holds output recorded from real Nix.
- `nix flake check` runs the Nix tests in `tests/nix`, rustfmt, Clippy, and the
  package tests.
- `tests/update-build-nix.sh` runs `update` and `build` with real Nix.

To run every real-Nix case, in parallel groups:

```bash
package="$(nix build --no-link --print-out-paths .#nfu)"
NFU_BIN="$package/bin/nfu" bash tests/update-build-nix.sh
```

To run some of them, name the cases from `run_case()` in the script:

```bash
NFU_BIN="$package/bin/nfu" bash tests/update-build-nix.sh standalone_example_workflow
```

The script needs Bash and Python 3.11 or newer. One case needs unprivileged
user namespaces; on Ubuntu, run
`sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` first.
