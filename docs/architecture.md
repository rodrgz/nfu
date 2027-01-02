# Architecture

The Rust CLI chooses package sources. The [Nix overlay](reference.md#overlay)
applies those choices when the flake evaluates. The two share one contract,
[`nfu.lock`](reference.md#nfulock), with independent readers in
[Rust](../src/lockfile/nfu_lock.rs) and [Nix](../lib/lock.nix). See
[Contributing](../CONTRIBUTING.md) for checks and submission guidelines.

## Dependency direction

The core defines traits for external operations.
[`src/cli/mod.rs`](../src/cli/mod.rs) connects those traits to the
[Git](../src/git) and [Nix](../src/nix) adapters.
The [architecture test](../tests/integration/architecture.rs) prevents the
following modules from importing `git`, `nix`, or `cli`.

| Core module | Responsibility |
| --- | --- |
| [`transaction`](../src/transaction) | Coordinate commands and define workspace and diagnostics interfaces. |
| [`resolution`](../src/resolution) | Select and verify package sources through the Nix interfaces. |
| [`policy`](../src/policy) | Parse the [`nfu` output](reference.md#the-nfu-output), and take each target's policy from its [Nix module](../modules) or else from its entry there. |
| [`lockfile`](../src/lockfile) | Parse, compare, and write both lockfiles. |
| [`history`](../src/history) | Store and query build receipts. |
| [`shared`](../src/shared) | Supervise processes, handle signals, lock runs, and write files atomically. |

## Transactions

Writers acquire a repository-wide lock before removing abandoned worktrees.
`nfu` records each worktree under `.git/nfu/worktrees` before adding it, and
removes only recorded ones that are still detached. The name of a directory
doesn't make it `nfu`'s.
`update` and `build` snapshot `HEAD` and both lockfiles, verify the snapshot,
and copy tracked files from disk into a detached worktree. The
[Git adapter](../src/git/worktree.rs) skips submodules and disables hooks.

The targets come from the `nfu` output of the flake, which `nfu` evaluates
once per run with `nix eval --json --no-update-lock-file .#.nfu`. `update`
reads it in the worktree after refreshing the inputs, because that
evaluation must not have to change `flake.lock`. `build` reads it in the
worktree after checking the locked inputs. `status` reads it in the
checkout, and shows the locks and the history if Nix can't evaluate it. A
failure to read the output never counts as a flake without targets, because
`update` drops the overrides of targets that are gone.

[`update`](../src/transaction/update.rs) resolves all selected targets against
one input graph. Before publishing the result, it compares the tracked files of
the checkout with those it copied. If they differ, it copies them again, with
the new lockfiles, and reads the `nfu` output and the policy of each selected
target there. It publishes nothing if one of these changed, if the set of
targets changed in a run of all targets, or if it can't read them. It repeats
this until the checkout matches the copy it read. Without an edit, this costs
no Nix evaluation.
[`rollback`](../src/transaction/rollback.rs) obtains its baseline from Git and
reads no configuration: the `primary` input recorded in `nfu.lock` tells which
overrides depend on an input.
Both use [`promote.rs`](../src/transaction/promote.rs) to recheck `HEAD` and
the lockfiles for concurrent edits before writing.

`update` also deletes the saved preview before writing, and stops if it can't,
because a preview that stays could replace the next refresh.

Each file replacement is atomic. Before the second one, `nfu` checks again
that `nfu.lock` is the file it read. If that fails or the write does, `nfu`
attempts to restore `flake.lock` only if it still contains the bytes `nfu`
wrote. It reports any recovery failure. An editor doesn't take the lock of
`nfu`, so an edit saved between a check and the replacement that follows is
still lost.

## Receipts

After a successful [build](../src/transaction/build.rs), `nfu` appends a
receipt to `history.jsonl`. The receipt identifies the target, installable,
and package sources. Its [BLAKE3 digests](../src/history/mod.rs) describe
the temporary worktree even if the checkout changed during the build.

| Digest | Input |
| --- | --- |
| `flakeLockBlake3` | Exact bytes of `flake.lock`. |
| `overridesBlake3` | This target's package names and override sources, excluding `reason` and `detail`. |
| `sourceBlake3` | Tracked paths, contents, executable bits, and symlink destinations, excluding lockfiles and submodules. |

The [history store](../src/history/jsonl_store.rs) indexes receipts by
target and installable for [`status`](reference.md#nfu-status). It also
indexes sources for [`last_known_good`](reference.md#fallback-order).
Secondary builds leave the previous primary source intact. The reader
warns about malformed or unsupported records and skips them without
editing the file.

## Reused results

[`plan.rs`](../src/transaction/plan.rs) stores two results per checkout.

1. `preview.json` holds a complete candidate. If the
   [preview fingerprint](reference.md#preview-an-update) matches, `update`
   can apply it immediately, even with `--locked`.
2. `last-update.json` caches checks by target. If pins, overrides, source,
   policy, Nix settings, and discovery code match, only overrides
   and planned local builds need another probe. `--locked` and `--dry-run`
   bypass this cache.

## Package resolution

The CLI embeds [`discovery.nix`](../lib/discovery.nix) and passes
[`channel-pkgs.nix`](../lib/channel-pkgs.nix) as an argument. The
[overlay](../lib/overlays.nix) imports the same file, so discovery and
evaluation use identical settings for fallback package sets.

[`inspect.nix`](../src/nix/inspect.nix) uses `builtins.tryEval` to return
package failures, versions, and overlay markers as structured data. Type
errors can escape `tryEval`. In that case, `nfu` evaluates the package set
separately. Explicit discovery bisects the list to isolate a failing package.

Of the Nix error kinds, only `NixFailureKind::EvalOrBuildFailure` can
trigger a [fallback](../src/resolution/waterfall.rs). A failed dry run for
a package that already evaluated stops resolution. So does a Git remote that
can't be read, because a missing credential says nothing about the package.
A cache lacks a path only if Nix names that store path as invalid. Other
errors of the query stop resolution. Unrecovered network
errors can invalidate a probe even if Nix exits successfully. For builds
and flake checks, the exit status determines success.

## Processes

[Child processes](../src/shared/process.rs) run in separate sessions with
standard input closed. If `nfu` stops waiting early or output streams stay
open five seconds after exit, it kills the process group. Processes that
leave the group can survive cleanup. Output shown live is kept for
diagnostics only up to its first 1 MiB and last 8 MiB, with a note between
them.

The `nfu` binary installs the signal handlers, not the library function
`run`. The first [stop signal](../src/shared/signal.rs) allows cleanup. A second
kills the active group and exits immediately. The CLI preserves an inherited
`SIGHUP` ignore setting and maps `FailureKind` to
[exit codes](reference.md#exit-codes) in [`failure.rs`](../src/cli/failure.rs).
