#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/nfu-real-nix.XXXXXX")"
cleanup() {
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

if [ -z "${NFU_BIN:-}" ]; then
  cargo build --locked --quiet --manifest-path "$REPO_ROOT/Cargo.toml"
  NFU_BIN="$REPO_ROOT/target/debug/nfu"
fi

SYSTEM="$(nix eval --impure --raw --expr builtins.currentSystem)"
NIXPKGS_PATH="$(nix eval --impure --raw --expr "(builtins.getFlake (toString \"$REPO_ROOT\")).inputs.nixpkgs.outPath")"

init_git_repo() {
  local dir="$1"
  mkdir -p "$dir"
  git -C "$dir" init -q -b main
  git -C "$dir" config user.name "Test User"
  git -C "$dir" config user.email "test@example.com"
}

ifd_rejected_before_lock_write() {
  local unique
  unique="$(date +%s%N)-$$"

  # Case 1: evaluation performs IFD via builtins.readFile on an unbuilt derivation.
  local dir="$TMP_ROOT/ifd-eval"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";

  outputs = { nixpkgs, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
      drv = pkgs.writeText "nfu-ifd-$unique" "hi";
      content = builtins.readFile drv;
    in {
      packages."$SYSTEM".default = pkgs.writeText "nfu-ifd-out-$unique" content;
    };
}
EOF
  cat > "$dir/nfu.toml" <<EOF
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"

[targets.default]
type = "flake-attr"
attr = "packages.$SYSTEM.default"
checks = false

[fallback]
enable = false

[packages]
mode = "explicit"
include = []
EOF
  printf '{\n  "overrides": {},\n  "version": 1\n}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.toml nfu.lock
  (cd "$dir" && nix --extra-experimental-features "nix-command flakes" flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: initial ifd fixture"

  cp "$dir/flake.lock" "$TMP_ROOT/ifd-eval-flake.lock.before"
  cp "$dir/nfu.lock" "$TMP_ROOT/ifd-eval-nfu.lock.before"

  local stderr_file="$TMP_ROOT/ifd-eval.stderr"
  set +e
  (cd "$dir" && "$NFU_BIN" update) >"$TMP_ROOT/ifd-eval.stdout" 2>"$stderr_file"
  local rc=$?
  set -e
  if [ "$rc" -ne 1 ]; then
    echo "expected exit 1 for IFD evaluation, got $rc" >&2
    cat "$stderr_file" >&2
    return 1
  fi
  if ! grep -qi "allow-import-from-derivation" "$stderr_file"; then
    echo "expected IFD cause on stderr, got:" >&2
    cat "$stderr_file" >&2
    return 1
  fi
  cmp -s "$dir/flake.lock" "$TMP_ROOT/ifd-eval-flake.lock.before"
  cmp -s "$dir/nfu.lock" "$TMP_ROOT/ifd-eval-nfu.lock.before"

  # Case 2: flake.nix sets nixConfig.allow-import-from-derivation = true.
  local dir_cfg="$TMP_ROOT/ifd-nixconfig"
  init_git_repo "$dir_cfg"
  cat > "$dir_cfg/flake.nix" <<EOF
{
  nixConfig = {
    allow-import-from-derivation = true;
  };

  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";

  outputs = { nixpkgs, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
    in {
      packages."$SYSTEM".default = pkgs.writeText "nfu-nixcfg-$unique" "ok";
    };
}
EOF
  cp "$dir/nfu.toml" "$dir_cfg/nfu.toml"
  cp "$dir/nfu.lock" "$dir_cfg/nfu.lock"
  git -C "$dir_cfg" add flake.nix nfu.toml nfu.lock
  (cd "$dir_cfg" && nix --extra-experimental-features "nix-command flakes" flake lock) >/dev/null 2>&1
  git -C "$dir_cfg" add flake.lock
  git -C "$dir_cfg" commit -q -m "chore: initial nixConfig ifd fixture"

  cp "$dir_cfg/flake.lock" "$TMP_ROOT/ifd-cfg-flake.lock.before"
  cp "$dir_cfg/nfu.lock" "$TMP_ROOT/ifd-cfg-nfu.lock.before"

  local stderr_cfg="$TMP_ROOT/ifd-cfg.stderr"
  set +e
  (cd "$dir_cfg" && "$NFU_BIN" update) >"$TMP_ROOT/ifd-cfg.stdout" 2>"$stderr_cfg"
  rc=$?
  set -e
  if [ "$rc" -ne 1 ]; then
    echo "expected exit 1 for nixConfig IFD, got $rc" >&2
    cat "$stderr_cfg" >&2
    return 1
  fi
  if ! grep -qi "allow-import-from-derivation" "$stderr_cfg"; then
    echo "expected allow-import-from-derivation cause on stderr, got:" >&2
    cat "$stderr_cfg" >&2
    return 1
  fi
  cmp -s "$dir_cfg/flake.lock" "$TMP_ROOT/ifd-cfg-flake.lock.before"
  cmp -s "$dir_cfg/nfu.lock" "$TMP_ROOT/ifd-cfg-nfu.lock.before"

  echo "ifd_rejected_before_lock_write ok"
}

build_rejects_stale_pin_graph() {
  local dep_a="$TMP_ROOT/dep-a"
  local dep_b="$TMP_ROOT/dep-b"
  init_git_repo "$dep_a"
  cat > "$dep_a/flake.nix" <<EOF
{
  outputs = { self }: { value = "a"; };
}
EOF
  git -C "$dep_a" add flake.nix
  git -C "$dep_a" commit -q -m "chore: dep a"

  init_git_repo "$dep_b"
  cat > "$dep_b/flake.nix" <<EOF
{
  outputs = { self }: { value = "b"; };
}
EOF
  git -C "$dep_b" add flake.nix
  git -C "$dep_b" commit -q -m "chore: dep b"

  local dir="$TMP_ROOT/stale-pin-graph"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs.url = "path:$NIXPKGS_PATH";
    dep_a.url = "git+file://$dep_a";
  };

  outputs = { nixpkgs, dep_a, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
    in {
      packages."$SYSTEM".default = pkgs.writeText "nfu-stale-graph" dep_a.value;
    };
}
EOF
  cat > "$dir/nfu.toml" <<EOF
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"

[targets.default]
type = "flake-attr"
attr = "packages.$SYSTEM.default"
checks = false

[fallback]
enable = false

[packages]
mode = "explicit"
include = []
EOF
  git -C "$dir" add flake.nix nfu.toml
  git -C "$dir" commit -q -m "chore: initial stale-graph repo"

  (cd "$dir" && "$NFU_BIN" update) >/dev/null
  git -C "$dir" add flake.lock nfu.lock
  git -C "$dir" commit -q -m "chore: lock initial graph"

  # Add an undeclared/unlocked input without re-running nfu update.
  cat > "$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs.url = "path:$NIXPKGS_PATH";
    dep_a.url = "git+file://$dep_a";
    extra.url = "git+file://$dep_b";
  };

  outputs = { nixpkgs, dep_a, extra, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
    in {
      packages."$SYSTEM".default = pkgs.writeText "nfu-stale-graph" "\${dep_a.value}-\${extra.value}";
    };
}
EOF
  cp "$dir/flake.lock" "$TMP_ROOT/stale-flake.lock.before"
  cp "$dir/nfu.lock" "$TMP_ROOT/stale-nfu.lock.before"

  local stderr_file="$TMP_ROOT/stale-graph.stderr"
  set +e
  (cd "$dir" && "$NFU_BIN" build) >"$TMP_ROOT/stale-graph.stdout" 2>"$stderr_file"
  local rc=$?
  set -e
  if [ "$rc" -ne 1 ]; then
    echo "expected exit 1 for stale pin graph, got $rc" >&2
    cat "$stderr_file" >&2
    return 1
  fi
  if ! grep -q "extra" "$stderr_file" || ! grep -q "nfu update" "$stderr_file"; then
    echo "expected input 'extra' and 'nfu update' guidance on stderr, got:" >&2
    cat "$stderr_file" >&2
    return 1
  fi
  cmp -s "$dir/flake.lock" "$TMP_ROOT/stale-flake.lock.before"
  cmp -s "$dir/nfu.lock" "$TMP_ROOT/stale-nfu.lock.before"

  echo "build_rejects_stale_pin_graph ok"
}

default_build_preserves_result_link() {
  local dir="$TMP_ROOT/default-build"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";

  outputs = { nixpkgs, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
    in {
      packages."$SYSTEM".default = pkgs.writeText "nfu-default-out" "ok";
    };
}
EOF
  cat > "$dir/nfu.toml" <<EOF
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"

[targets.default]
type = "flake-attr"
attr = "packages.$SYSTEM.default"
checks = false

[fallback]
enable = false

[packages]
mode = "explicit"
include = []
EOF
  git -C "$dir" add flake.nix nfu.toml
  git -C "$dir" commit -q -m "chore: default build fixture"

  (cd "$dir" && "$NFU_BIN" update) >/dev/null
  ln -s /nix/store/existing-result-sentinel "$dir/result"

  local report
  report="$(cd "$dir" && "$NFU_BIN" build --json)"
  python3 - "$report" "$dir/result" <<'PY'
import json, os, sys
report = json.loads(sys.argv[1])
result_path = sys.argv[2]
assert report["action"] == "build", report
assert report["phase"] == "validated", report
assert report["outLinks"] == [], report
assert len(report["outPaths"]) == 1, report
out_path = report["outPaths"][0]
assert out_path.startswith("/nix/store/") and os.path.exists(out_path), out_path
assert os.readlink(result_path) == "/nix/store/existing-result-sentinel", os.readlink(result_path)
PY

  echo "default_build_preserves_result_link ok"
}

output_links_follow_nix_naming() {
  local dir="$TMP_ROOT/multi-output"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";

  outputs = { nixpkgs, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
    in {
      packages."$SYSTEM".default = pkgs.runCommand "nfu-multi" {
        outputs = [ "out" "dev" ];
      } ''
        mkdir -p "\$out" "\$dev"
        echo "out-content" > "\$out/a"
        echo "dev-content" > "\$dev/b"
      '';
    };
}
EOF
  cat > "$dir/nfu.toml" <<EOF
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"

[targets.default]
type = "flake-attr"
attr = "packages.$SYSTEM.default^*"
checks = false

[fallback]
enable = false

[packages]
mode = "explicit"
include = []
EOF
  git -C "$dir" add flake.nix nfu.toml
  git -C "$dir" commit -q -m "chore: multi-output fixture"

  (cd "$dir" && "$NFU_BIN" update) >/dev/null
  local report
  report="$(cd "$dir" && "$NFU_BIN" build --out-link result --json)"
  python3 - "$report" "$dir" <<'PY'
import json, os, sys
report = json.loads(sys.argv[1])
repo = sys.argv[2]
result_out = os.path.join(repo, "result")
result_dev = os.path.join(repo, "result-dev")
assert os.path.islink(result_out), result_out
assert os.path.islink(result_dev), result_dev
out_target = os.readlink(result_out)
dev_target = os.readlink(result_dev)
assert os.path.isfile(os.path.join(result_out, "a")), out_target
assert os.path.isfile(os.path.join(result_dev, "b")), dev_target
assert set(report["outLinks"]) == {result_out, result_dev}, report
assert set(report["outPaths"]) == {out_target, dev_target}, report
PY

  # Regular file collision must exit 1 and preserve bytes.
  rm -f "$dir/result" "$dir/result-dev"
  printf 'preserve-regular-file\n' > "$dir/result"
  local stderr_file="$TMP_ROOT/collision.stderr"
  set +e
  (cd "$dir" && "$NFU_BIN" build --out-link result) >"$TMP_ROOT/collision.stdout" 2>"$stderr_file"
  local rc=$?
  set -e
  if [ "$rc" -ne 1 ]; then
    echo "expected exit 1 on regular-file collision, got $rc" >&2
    cat "$stderr_file" >&2
    return 1
  fi
  if [ -L "$dir/result" ] || [ ! -f "$dir/result" ]; then
    echo "expected regular file at $dir/result" >&2
    return 1
  fi
  if [ "$(cat "$dir/result")" != "preserve-regular-file" ]; then
    echo "regular file contents mutated" >&2
    return 1
  fi

  echo "output_links_follow_nix_naming ok"
}

standalone_example_workflow() {
  local dep="$TMP_ROOT/standalone-dep"
  init_git_repo "$dep"
  cat > "$dep/flake.nix" <<EOF
{
  outputs = { self }: { greeting = "hello-standalone"; };
}
EOF
  git -C "$dep" add flake.nix
  git -C "$dep" commit -q -m "chore: standalone dep"

  local dir="$TMP_ROOT/standalone-app"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs.url = "path:$NIXPKGS_PATH";
    dep.url = "git+file://$dep";
  };

  outputs = { nixpkgs, dep, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
    in {
      packages."$SYSTEM".default = pkgs.writeText "nfu-standalone" dep.greeting;
    };
}
EOF
  git -C "$dir" add flake.nix
  git -C "$dir" commit -q -m "chore: standalone flake without locks"

  local init_json
  init_json="$(cd "$dir" && "$NFU_BIN" init --attr "packages.$SYSTEM.default" --json)"
  python3 - "$init_json" "$dir/nfu.toml" <<'PY'
import json, sys, tomllib
report = json.loads(sys.argv[1])
assert report["type"] == "flake-attr", report
assert report["target"] == "default", report
with open(sys.argv[2], "rb") as fh:
    cfg = tomllib.load(fh)
assert cfg["targets"]["default"]["type"] == "flake-attr", cfg
assert cfg["packages"]["mode"] == "explicit", cfg
assert cfg["packages"]["include"] == [], cfg
PY
  test -f "$dir/nfu.lock"
  test ! -e "$dir/flake.lock"

  git -C "$dir" add nfu.toml nfu.lock

  local update_json
  update_json="$(cd "$dir" && "$NFU_BIN" update --json)"
  test -f "$dir/flake.lock"
  test -f "$dir/nfu.lock"

  local build_json
  build_json="$(cd "$dir" && "$NFU_BIN" build --json)"
  local status_json
  status_json="$(cd "$dir" && "$NFU_BIN" status --json)"

  python3 - "$update_json" "$build_json" "$status_json" "$REPO_ROOT/examples/minimal/flake.nix" "$REPO_ROOT/docs/reference.md" <<'PY'
import json, os, sys
upd = json.loads(sys.argv[1])
bld = json.loads(sys.argv[2])
st = json.loads(sys.argv[3])
assert upd["phase"] == "prepared", upd
assert bld["phase"] == "validated", bld
assert len(bld["outPaths"]) == 1 and os.path.exists(bld["outPaths"][0]), bld
assert st["lockPairStatus"] == "validated", st

with open(sys.argv[4], "r", encoding="utf-8") as fh:
    minimal = fh.read()
for forbidden in ("nixosConfigurations", "darwinConfigurations", "homeConfigurations"):
    assert forbidden not in minimal, forbidden

with open(sys.argv[5], "r", encoding="utf-8") as fh:
    ref = fh.read()
assert "default.nix" in ref and "<nixpkgs>" in ref and "import ./default.nix" in ref, "missing hybrid channel example in docs/reference.md"
PY

  echo "standalone_example_workflow ok"
}

workflow_reference_documents_commands() {
  python3 - "$REPO_ROOT/README.md" "$REPO_ROOT/docs/reference.md" <<'PY'
import re, sys

with open(sys.argv[1], "r", encoding="utf-8") as fh:
    readme = fh.read()
with open(sys.argv[2], "r", encoding="utf-8") as fh:
    ref = fh.read()

for name, text in [("README.md", readme), ("docs/reference.md", ref)]:
    # Order: nfu update -> git diff -> nfu build
    m_upd = re.search(r"nfu update\b", text)
    assert m_upd, f"{name}: missing nfu update"
    m_diff = re.search(r"git diff\b", text[m_upd.start():])
    assert m_diff, f"{name}: missing git diff after nfu update"
    m_bld = re.search(r"nfu build\b", text[m_upd.start() + m_diff.start():])
    assert m_bld, f"{name}: missing nfu build after git diff"
    assert "update --dry-run" in text, f"{name}: missing update --dry-run"
    assert "update --locked" in text, f"{name}: missing update --locked"

# Retired commands must not be taught as active workflow in README.md.
assert not re.search(r"\bnfu (plan|retry)\b", readme), "README.md still mentions nfu plan/retry"

# Reference documents exit codes 0, 1, 2 and distinct NixOS workflow steps.
for needle in (
    "`0`",
    "`1`",
    "`2`",
    "nix flake update",
    "nix flake lock",
    "nfu build --out-link result",
    "nixos-rebuild switch",
):
    assert needle in ref, f"docs/reference.md missing {needle!r}"
PY

  echo "workflow_reference_documents_commands ok"
}

run_case() {
  local name="$1"
  case "$name" in
    ifd_rejected_before_lock_write)
      ifd_rejected_before_lock_write
      ;;
    build_rejects_stale_pin_graph)
      build_rejects_stale_pin_graph
      ;;
    default_build_preserves_result_link)
      default_build_preserves_result_link
      ;;
    output_links_follow_nix_naming)
      output_links_follow_nix_naming
      ;;
    standalone_example_workflow)
      standalone_example_workflow
      ;;
    workflow_reference_documents_commands)
      workflow_reference_documents_commands
      ;;
    *)
      echo "unknown test case: $name" >&2
      return 2
      ;;
  esac
}

if [ "$#" -gt 0 ]; then
  for case_name in "$@"; do
    run_case "$case_name"
  done
else
  ifd_rejected_before_lock_write
  build_rejects_stale_pin_graph
  default_build_preserves_result_link
  output_links_follow_nix_naming
  standalone_example_workflow
  workflow_reference_documents_commands
fi
