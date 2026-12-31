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
detached worktree, and copy the tracked files into it as they are on disk.
Hooks don't run there, and submodules aren't checked out. Nix leaves submodules
out of a flake's source by default, so only a flake that sets
`inputs.self.submodules = true` is refused.

Before writing to the checkout, `update` verifies the snapshot and `nfu.toml`,
so that a concurrent edit stops the run. `rollback` verifies the snapshot too.
`build` doesn't, because its receipt describes the worktree, whatever happens to
the checkout. The locks are written one after the other. If the second write
fails, `nfu` restores the first file and reports it if that fails too.

`update` never records a validation. `build` never refreshes inputs or picks a
new fallback. `nfu` never commits, activates a system, or changes the Git
index.

## Receipts

A successful `build` appends one line to `history.jsonl`. It has the target, its
installable, and BLAKE3 digests of `flake.lock` (`flakeLockBlake3`), of the
target's overrides without their `reason` and `detail` (`overridesBlake3`), and
of the tracked files that were built (`sourceBlake3`). `status` compares these
with the checkout.

The line also has the source of each managed package, which is where
`last_known_good` looks. A build from the secondary input keeps the previous
primary record. A line that is damaged, has an unknown `schemaVersion`, or lacks
a required field is skipped with a warning on stderr and stays in the file.

## Reused results

`preview.json` has the last dry run and a fingerprint of all it depends on: the
options, `HEAD`, both locks, `nfu.toml`, the tracked files, the history, and the
Nix settings without access tokens. `last-update.json` has the package checks of
the last update. If nothing changed since, the next `update` only checks packages
with an override or a planned local build. `--locked` and `--dry-run` always
check everything.

## Failures

A fallback step fails only for something about its package: it doesn't
evaluate there, it needs a local build where a binary is required, or the
named cache lacks part of its closure. A `NixFailureKind` other than
`EvalOrBuildFailure` stops the run, because it says nothing about the package.
So does a failed dry run of a package that evaluates. A network error that Nix
reports counts even if Nix exits successfully, but not if a retry recovered from
it. When Nix checks or builds, only its exit status decides if it succeeded.

Whether a package evaluates comes from data, not from Nix's messages.
`src/nix/inspect.nix` asks under `tryEval`, with the version and the overlay's
markers. A type error gets past `tryEval` and fails the whole evaluation, so
`nfu` then evaluates the package set on its own to tell whose error it is.
Explicit discovery halves its list to find the packages with such an error.

One `FailureKind` says why a run ended: `failure`, `network`, `machine`,
`no-acceptable-source` or `interrupted`. It is set where the cause is still
known, and `TransactionError` carries it to the CLI with the path of the
diagnostic log. Only `cli/failure.rs` knows exit codes, and it reports any
failure after a signal as `interrupted`. Matches on the kind have no wildcard
arm, so a new kind has to be placed.

## Processes

Each command runs in a new session with no standard input, so it can't prompt.
Its process group is killed if `nfu` stops waiting for it early. After the
command exits, `nfu` waits up to five seconds for its output to close, then
stops the group and reports the open streams. A process that left the group can
outlive it.

The first signal lets the run clean up, and the exit code is 128 plus its
number. The second kills the running command and exits at once with 128 plus its
own. `SIGHUP` stays ignored if it already is, as under `nohup`.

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
- `tests/fixtures/nix-output` and `tests/fixtures/nix-inspect` hold output
  recorded from real Nix.
- `nix flake check` runs the Nix tests in `tests/nix`, rustfmt, Clippy, and the
  package tests.
- `tests/update-build-nix.sh` runs `update` and `build` with real Nix.
  [Contributing](../CONTRIBUTING.md#run-the-checks) says how to run it.
