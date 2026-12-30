# Recorded `nix eval` answers

Real output of the expression that nfu uses to inspect packages
(`src/nix/inspect.nix`), from Nix 2.36.1 on x86_64-linux and the nixpkgs in
`flake.lock`. The integration tests' fake `nix` builds its answers from these
files. Local paths are replaced with `/fixture`. Re-record from a real run when
Nix or the expression changes; do not edit by hand.

| File | Exit | Situation |
| --- | --- | --- |
| `evaluates.json` | 0 | A package that evaluates and carries the `nfuInput` marker |
| `broken.json` | 0 | A package marked broken: `tryEval` catches the refusal |
| `broken.stderr` | 1 | `nix eval --raw` of that package's `drvPath` |
| `type-error.stderr` | 1 | A package called with an unexpected argument: `tryEval` cannot catch it |
