# Contributing to nfu

Bug reports, documentation fixes, and code changes are welcome. The
[GNU Hello tutorial](docs/tutorial.md) gives you a small flake for testing
changes without touching a system configuration.
[Architecture](docs/architecture.md) describes how the code is organized.

## Report a problem

Include the exact command, the expected result, and what happened. A small
reproducible flake helps. For update and build failures, include what you can
from this list.

- The output of `nfu --version`, `nix --version`, and
  `nix eval --impure --raw --expr builtins.currentSystem`.
- The target type, relevant parts of `nfu.toml`, and any `programs.nfu`
  settings that affect the package.
- The relevant lines from `nfu status -v` or the failure log it points to.
  Copy them before another successful update or build clears the log.

Remove tokens, private cache URLs, and sensitive paths before sharing logs
or lockfiles.

## Run the checks

From a clone with Nix flakes enabled, run the checks relevant to your
change. The flake provides the Rust development tools.

```bash
nix develop -c cargo fmt --all --check
nix develop -c env CARGO_BUILD_WARNINGS=deny cargo clippy --locked --all-targets
nix develop -c cargo test --locked
nix develop -c env CARGO_BUILD_WARNINGS=deny cargo doc --no-deps --locked
nix flake check
```

The Rust CLI tests use a stub for `nix`. For the end-to-end tests with real
Nix, use Bash and Python 3.11 or newer. Without arguments the script runs every
case in parallel groups; pass case names from its `run_case()` to run only
those. Some cases build in a throwaway store, which needs unprivileged user
namespaces; on Ubuntu, run
`sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` first.

```bash
package="$(nix build --no-link --print-out-paths .#nfu)"
NFU_BIN="$package/bin/nfu" bash tests/update-build-nix.sh
```

The [CI workflow](.github/workflows/ci.yml) runs these checks and the
real-Nix tests. It also checks the minimum Rust version and runs selected
tests with Miri.

## Submit a change

- Include a regression test for a bug fix when possible. For changes to
  `nfu.lock` v1, cover both the Rust and Nix readers with the
  [shared fixtures](tests/fixtures/lock-v1).
- Stage new files needed by the flake. For new package or test inputs
  outside `src/`, check the source filter in [nix/package.nix](nix/package.nix).
- If CLI behavior changes, update the [README](README.md) and
  [reference](docs/reference.md) as needed. The README also feeds rustdoc.
- Use Conventional Commits, such as `docs: clarify rollback behavior`.
  In the pull request, describe the user-visible change and how you
  tested it.
