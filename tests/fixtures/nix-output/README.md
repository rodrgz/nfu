# Recorded Nix output

Real stderr from Nix 2.36.1 on x86_64-linux, used to test how nfu classifies it.
Local ports and paths are replaced with `127.0.0.1:8080` and the default `/nix/var`
paths. Re-record from a real run when Nix changes its messages; do not edit by hand.

Each command was `nix build --dry-run --log-format raw` against a throwaway store,
except `cache-failed-exit-1`, which also used a cache that only fails on narinfo,
and the two `builder-failure` files, real `nix build` runs of a derivation whose
builder exits 1, and the two `unlocked-input` files, real `nix flake update --option
warn-dirty true` runs of Nix 2.34.9 and 2.36.1 with uncommitted changes in a
`git+file` input and in the flake itself; their repositories are renamed
`/fixture/b` and `/fixture/main`. The `git` files are real `nix flake metadata` runs of
a `git+ssh` or `git+https` flake on GitHub.

| File | Exit | Situation |
| --- | --- | --- |
| `build-plan.stderr` | 0 | One derivation to build |
| `retry-recovered-single-line.stderr` | 0 | HTTP 503 once, then success |
| `retry-recovered-multi-line.stderr` | 0 | The same, with a response body |
| `cache-failed-exit-0.stderr` | 0 | The cache never answers `nix-cache-info` |
| `cache-failed-exit-0-multi-line.stderr` | 0 | The same, with a response body |
| `cache-failed-exit-1.stderr` | 1 | The cache never answers a narinfo request |
| `http-401.stderr` | 1 | The cache refuses the request |
| `git-publickey.stderr` | 1 | The SSH server takes no key that git has |
| `git-unknown-host.stderr` | 1 | The SSH host key is not known |
| `git-private-https.stderr` | 1 | The repository is private or does not exist |
| `git-missing-ref.stderr` | 1 | The repository has no such branch |
| `daemon-unreachable.stderr` | 1 | Nothing listens on the daemon socket |
| `disk-full.stderr` | 1 | The store is on a full disk |
| `disk-full-writing.stderr` | 1 | The disk fills up while `nix eval` adds a path to the store |
| `builder-failure.stderr` | 1 | A builder fails; its log quotes a retry note |
| `builder-failure-verbose.stderr` | 1 | The same with `-L`; its log says "retrying in" |
| `unlocked-input-2.34.stderr` | 0 | Nix does not write `flake.lock` |
| `unlocked-input-2.36.stderr` | 0 | The same |
