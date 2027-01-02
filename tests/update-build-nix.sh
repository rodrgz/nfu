#!/usr/bin/env bash
set -euo pipefail

# Usage: update-build-nix.sh [case...]
# Without case names, runs every case in parallel groups.
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [ -z "${NFU_BIN:-}" ]; then
  cargo build --locked --quiet --manifest-path "$REPO_ROOT/Cargo.toml"
  NFU_BIN="$REPO_ROOT/target/debug/nfu"
fi
# Which Nix the cases run with: the first one on PATH.
nix --version

# Runs each group of cases in its own run of this script.
run_groups() {
  # Every case in run_case() belongs to one group.
  local groups=(
    "update_allows_ifd_by_default a_lock_from_another_version_is_replaced_by_the_printed_command build_rejects_stale_pin_graph default_build_preserves_result_link output_links_follow_nix_naming"
    "standalone_example_workflow workflow_reference_documents_commands worktree_matches_nix_with_bracket_filenames build_verifies_input_override_provenance update_refuses_overrides_that_rebuild_dependents two_targets_share_pins_and_keep_their_own_validation packages_that_do_not_evaluate_fall_back an_input_with_uncommitted_changes_fails_the_update one_policy_source_per_target nfu_lib_hosts_attrs_resolve"
    "auto_discovery_preserves_broken_primary_package_override auto_discovery_requires_package_coverage"
    "path_last_known_good submodules_last_known_good release_cache_requires_local_substitution_and_remote_closure"
    "init_snippets_evaluate the_output_is_read_past_a_package_named_nfu a_broken_host_does_not_stop_the_others an_unreadable_output_keeps_the_locks a_preview_is_reused_without_a_flake_lock a_concurrent_edit_aborts_only_when_it_changes_the_policy"
    # Slow: it waits for Nix to retry downloads.
    "retried_downloads_pass_and_failed_caches_abort"
  )
  local failed=0 i cases
  # Not local: the traps outlive this function.
  pids=()
  logs="$(mktemp -d "${TMPDIR:-/tmp}/nfu-real-nix-logs.XXXXXX")"
  # Each group gets its own process group, so that interrupting this script can
  # stop all of them.
  set -m
  trap 'for i in "${pids[@]}"; do kill -TERM -- "-$i" 2>/dev/null || true; done; wait; exit 130' INT TERM HUP
  trap 'rm -rf "$logs"' EXIT
  for i in "${!groups[@]}"; do
    read -ra cases <<<"${groups[i]}"
    NFU_BIN="$NFU_BIN" bash "${BASH_SOURCE[0]}" "${cases[@]}" >"$logs/$i" 2>&1 </dev/null &
    pids+=("$!")
  done
  for i in "${!groups[@]}"; do
    if wait "${pids[i]}"; then
      echo "passed: ${groups[i]}"
    else
      failed=1
      echo "FAILED: ${groups[i]}" >&2
      cat "$logs/$i" >&2
    fi
  done
  return "$failed"
}

if [ "$#" -eq 0 ]; then
  run_groups
  exit
fi

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/nfu-real-nix.XXXXXX")"
cleanup() {
  chmod -R u+w "$TMP_ROOT" 2>/dev/null || true
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

SYSTEM="$(nix eval --impure --raw --expr builtins.currentSystem)"

# A bare path makes Nix copy the whole directory, target/ and .git included, into
# the store. shallow=1 because CI checkouts have no history.
REPO_FLAKE="git+file://$REPO_ROOT?shallow=1"
REPO_SOURCE="$(nix eval --impure --raw --expr "(builtins.getFlake \"$REPO_FLAKE\").outPath")"
if [ -e "$REPO_SOURCE/.git" ] || [ -e "$REPO_SOURCE/target" ]; then
  echo "the repository source in the store has untracked content: $REPO_SOURCE" >&2
  exit 1
fi
NIXPKGS_PATH="$(nix eval --impure --raw --expr "(builtins.getFlake \"$REPO_FLAKE\").inputs.nixpkgs.outPath")"

init_git_repo() {
  local dir="$1"
  mkdir -p "$dir"
  git -C "$dir" init -q -b main
  git -C "$dir" config user.name "Test User"
  git -C "$dir" config user.email "test@example.com"
}

update_allows_ifd_by_default() {
  local unique
  unique="$(date +%s%N)-$$"

  # Force evaluation to read a fresh derivation, even when probing only drvPath.
  local dir="$TMP_ROOT/ifd-eval"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";

  outputs = { nixpkgs, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
      drv = pkgs.writeText "nfu-ifd-$unique" "ok";
      content = builtins.readFile drv;
    in {
      nfu = import ./nfu.nix;
      packages."$SYSTEM".default = assert content == "ok"; pkgs.writeText "nfu-ifd-out-$unique" content;
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.default = {
    attr = "packages.$SYSTEM.default";
    checks = false;
    fallback.enable = false;
  };
}
EOF
  printf '{\n  "targets": {},\n  "version": 1\n}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.nix nfu.lock
  (cd "$dir" && nix --extra-experimental-features "nix-command flakes" flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: initial ifd fixture"

  cp "$dir/flake.lock" "$TMP_ROOT/ifd-eval-flake.lock.before"
  cp "$dir/nfu.lock" "$TMP_ROOT/ifd-eval-nfu.lock.before"

  (cd "$dir" && "$NFU_BIN" update --dry-run)
  cmp "$dir/flake.lock" "$TMP_ROOT/ifd-eval-flake.lock.before"
  cmp "$dir/nfu.lock" "$TMP_ROOT/ifd-eval-nfu.lock.before"

  # Force fresh evaluation instead of reusing the preview.
  (cd "$dir" && "$NFU_BIN" update --locked)
  test -s "$dir/nfu.lock"

  sed -i '/^  inputs.nixpkgs.url/i\  nixConfig.allow-import-from-derivation = true;' "$dir/flake.nix"
  (cd "$dir" && "$NFU_BIN" update)

  echo "update_allows_ifd_by_default ok"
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
      nfu = import ./nfu.nix;
      packages."$SYSTEM".default = pkgs.writeText "nfu-stale-graph" dep_a.value;
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.default = {
    attr = "packages.$SYSTEM.default";
    checks = false;
    fallback.enable = false;
  };
}
EOF
  git -C "$dir" add flake.nix nfu.nix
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
      nfu = import ./nfu.nix;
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
      nfu = import ./nfu.nix;
      packages."$SYSTEM".default = pkgs.writeText "nfu-default-out" "ok";
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.default = {
    attr = "packages.$SYSTEM.default";
    checks = false;
    fallback.enable = false;
  };
}
EOF
  git -C "$dir" add flake.nix nfu.nix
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
      nfu = import ./nfu.nix;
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
  cat > "$dir/nfu.nix" <<EOF
{
  targets.default = {
    attr = "packages.$SYSTEM.default^*";
    checks = false;
    fallback.enable = false;
  };
}
EOF
  git -C "$dir" add flake.nix nfu.nix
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
  python3 - "$init_json" <<'PY'
import json, sys
report = json.loads(sys.argv[1])
assert report["type"] == "flake-attr", report
assert report["target"] == "default", report
assert report["configuredTargets"] is None, report
PY
  test -f "$dir/nfu.lock"
  test ! -e "$dir/flake.lock"

  # Paste the printed entry into the outputs.
  (cd "$dir" && "$NFU_BIN" init --attr "packages.$SYSTEM.default") >"$dir/init.out"
  snippet_block "$dir/init.out" 'nfu.targets.default = {' '};' >"$dir/entry.nix"
  sed -i "/^    in {\$/r $dir/entry.nix" "$dir/flake.nix"
  rm "$dir/init.out" "$dir/entry.nix"

  git -C "$dir" add flake.nix nfu.lock

  local update_json
  update_json="$(cd "$dir" && "$NFU_BIN" update --json)"
  test -f "$dir/flake.lock"
  test -f "$dir/nfu.lock"

  local build_json
  build_json="$(cd "$dir" && "$NFU_BIN" build --json)"
  # Nix sees only files that Git knows, and nfu adds none.
  (cd "$dir" && "$NFU_BIN" status --json) |
    python3 -c 'import json, sys; report = json.load(sys.stdin); assert report["lockPairStatus"] == "unknown", report'
  git -C "$dir" add flake.lock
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

one_policy_source_per_target() {
  local dir="$TMP_ROOT/module-policy"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs.url = "path:$NIXPKGS_PATH";
    nfu = {
      url = "path:$REPO_SOURCE";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, nfu, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
      # The parts of NixOS that the nfu module and the CLI use.
      base = { lib, ... }: {
        options = {
          environment.systemPackages = lib.mkOption { type = lib.types.listOf lib.types.package; };
          nixpkgs.overlays = lib.mkOption { type = lib.types.listOf lib.types.unspecified; };
          assertions = lib.mkOption { type = lib.types.listOf lib.types.attrs; };
          system.build.toplevel = lib.mkOption { type = lib.types.package; };
        };
        config._module.args.pkgs = pkgs;
        config.system.build.toplevel = pkgs.writeText "nfu-module-host" "host";
      };
    in {
      nfu = import ./nfu.nix;
      nixosConfigurations.host = nixpkgs.lib.evalModules {
        modules = [ base nfu.nixosModules.default ./host.nix ];
      } // { inherit pkgs; };
    };
}
EOF
  cat > "$dir/host.nix" <<EOF
{
  programs.nfu = {
    enable = true;
    packages.policy.hello = { };
  };
}
EOF
  # Nothing of this policy works, so a run that used any of it would fail.
  local unusable='{
  targets.host = {
    attr = "nixosConfigurations.host";
    inputs.primary = "missing-input";
    packages.include = [ "doesNotExist" ];
  };
}'
  printf '%s\n' "$unusable" > "$dir/nfu.nix"
  printf '{\n  "targets": {},\n  "version": 1\n}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix host.nix nfu.nix nfu.lock
  git -C "$dir" commit -q -m "chore: initial module fixture"

  if (cd "$dir" && "$NFU_BIN" update >both.log 2>&1); then
    echo "update accepted a policy in two places" >&2
    return 1
  fi
  grep -qF 'Remove inputs, packages from nfu.targets.host, or set programs.nfu.enable = false' "$dir/both.log" ||
    { cat "$dir/both.log" >&2; return 1; }

  printf '{ targets.host.attr = "nixosConfigurations.host"; }\n' > "$dir/nfu.nix"
  (cd "$dir" && "$NFU_BIN" update -v >update.log 2>&1) || { cat "$dir/update.log" >&2; return 1; }
  grep -q 'policy from programs.nfu' "$dir/update.log"
  grep -q 'programs.nfu.packages.include' "$dir/update.log"
  (cd "$dir" && "$NFU_BIN" build >build.log 2>&1) || { cat "$dir/build.log" >&2; return 1; }

  # The error names a missing attribute, as a host without the module would.
  cp "$dir/nfu.lock" "$dir/nfu.lock.before"
  cat > "$dir/host.nix" <<EOF
{
  programs.nfu.enable = true;
  programs.nfu.packages.include = ({ }).nfu.include;
}
EOF
  if (cd "$dir" && "$NFU_BIN" update >error.log 2>&1); then
    echo "update took an error in the module for a host without the module" >&2
    return 1
  fi
  grep -qF "attribute 'nfu' missing" "$dir/error.log" || { cat "$dir/error.log" >&2; return 1; }
  cmp "$dir/nfu.lock.before" "$dir/nfu.lock"

  cat > "$dir/host.nix" <<EOF
{
  programs.nfu = {
    enable = true;
    applyOverlay = true;
    lockFile = ./nfu.lock;
    target = "laptop";
  };
}
EOF
  if (cd "$dir" && "$NFU_BIN" update >mismatch.log 2>&1); then
    echo "update accepted the overlay of another target" >&2
    return 1
  fi
  grep -qF 'set programs.nfu.target = "host"' "$dir/mismatch.log" || { cat "$dir/mismatch.log" >&2; return 1; }

  printf '{ programs.nfu.enable = false; }\n' > "$dir/host.nix"
  printf '%s\n' "$unusable" > "$dir/nfu.nix"
  if (cd "$dir" && "$NFU_BIN" update >disabled.log 2>&1); then
    echo "update ignored the entry although the module is disabled" >&2
    return 1
  fi
  grep -q 'missing-input' "$dir/disabled.log" || { cat "$dir/disabled.log" >&2; return 1; }

  echo "one_policy_source_per_target ok"
}

nfu_lib_hosts_attrs_resolve() {
  local dir="$TMP_ROOT/lib-hosts"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs.url = "path:$NIXPKGS_PATH";
    nfu = {
      url = "path:$REPO_SOURCE";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nfu, ... }: {
    nixosConfigurations = {
      plain.marker = "plain";
      "host.example".marker = "host.example";
      "1box".marker = "1box";
      broken = throw "nfu.lib.hosts evaluated a host";
    };
    darwinConfigurations."my mac".marker = "my mac";
    homeConfigurations."user@laptop".marker = "user@laptop";
    nfu.targets = nfu.lib.hosts self;
  };
}
EOF
  git -C "$dir" add flake.nix

  # .#.nfu, because .#nfu would be a package with that name.
  local targets
  targets="$(cd "$dir" && nix --extra-experimental-features "nix-command flakes" eval --json '.#.nfu.targets')"
  python3 - "$targets" >"$dir/installables" <<'PY'
import json, sys
targets = json.loads(sys.argv[1])
expected = {
    "plain": "nixosConfigurations.plain",
    "host.example": 'nixosConfigurations."host.example"',
    "1box": 'nixosConfigurations."1box"',
    "broken": "nixosConfigurations.broken",
    "my mac": 'darwinConfigurations."my mac"',
    "user@laptop": 'homeConfigurations."user@laptop"',
}
assert targets == {name: {"attr": attr} for name, attr in expected.items()}, targets
for name, target in targets.items():
    if name != "broken":
        print(name, target["attr"], sep="\t")
PY

  local name attr found
  while IFS=$'\t' read -r name attr; do
    found="$(cd "$dir" && nix --extra-experimental-features "nix-command flakes" eval --raw ".#$attr.marker" </dev/null)"
    [ "$found" = "$name" ] || { echo "$attr resolved to '$found', not '$name'" >&2; return 1; }
  done <"$dir/installables"

  sed -i '/homeConfigurations/a\    homeConfigurations.plain = throw "unused";\n    homeConfigurations."1box" = throw "unused";' "$dir/flake.nix"
  if (cd "$dir" && nix --extra-experimental-features "nix-command flakes" eval --json '.#.nfu.targets') >"$dir/repeated.log" 2>&1; then
    echo "nfu.lib.hosts accepted a name in two sections" >&2
    return 1
  fi
  local line
  for line in '"plain" is in nixosConfigurations and homeConfigurations' '"1box" is in nixosConfigurations and homeConfigurations'; do
    grep -qF "$line" "$dir/repeated.log" || { cat "$dir/repeated.log" >&2; return 1; }
  done
  # nfu shows the first line of an error, so that line must say it all.
  git -C "$dir" add flake.nix flake.lock
  git -C "$dir" commit -q -m "chore: repeated names"
  (cd "$dir" && "$NFU_BIN" status --target plain >status.log 2>&1) || { cat "$dir/status.log" >&2; return 1; }
  (cd "$dir" && "$NFU_BIN" init --target plain >init.log 2>&1) || { cat "$dir/init.log" >&2; return 1; }
  local log
  for log in status init; do
    for line in '"plain" is in nixosConfigurations and homeConfigurations' 'Pass only one section'; do
      grep -qF "$line" "$dir/$log.log" || { cat "$dir/$log.log" >&2; return 1; }
    done
  done

  echo "nfu_lib_hosts_attrs_resolve ok"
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

# Reference documents the exit codes and distinct NixOS workflow steps.
for needle in (
    "`0`",
    "`1`",
    "`2`",
    "`3`",
    "`4`",
    "nix flake update",
    "nix flake lock",
    "nfu build --out-link result",
    "nixos-rebuild switch",
):
    assert needle in ref, f"docs/reference.md missing {needle!r}"
PY

  echo "workflow_reference_documents_commands ok"
}

worktree_matches_nix_with_bracket_filenames() {
  local dir="$TMP_ROOT/bracket-pathspecs"
  init_git_repo "$dir"
  printf '"host1"\n' > "$dir/host1.nix"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";

  outputs = { nixpkgs, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
      hasBracket = builtins.pathExists (./. + "/host[1].nix");
    in {
      nfu = import ./nfu.nix;
      packages."$SYSTEM".default = pkgs.writeText "nfu-bracket-\${if hasBracket then "present" else "absent"}" "ok";
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.default = {
    attr = "packages.$SYSTEM.default";
    checks = false;
    fallback.enable = false;
  };
}
EOF
  printf '{\n  "targets": {},\n  "version": 1\n}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix host1.nix nfu.nix nfu.lock
  (cd "$dir" && nix --extra-experimental-features "nix-command flakes" flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: initial bracket fixture"

  # Stage a new file whose name acts as a glob matching host1.nix.
  printf '"bracket"\n' > "$dir/host[1].nix"
  git -C "$dir" --literal-pathspecs add "host[1].nix"

  local direct_out
  direct_out="$(cd "$dir" && nix eval --raw --no-update-lock-file ".#packages.$SYSTEM.default.outPath")"
  local build_json
  build_json="$(cd "$dir" && "$NFU_BIN" build --json)"
  python3 - "$direct_out" "$build_json" <<'PY'
import json, sys
direct_out = sys.argv[1]
report = json.loads(sys.argv[2])
assert "present" in direct_out, direct_out
assert report["outPaths"] == [direct_out], (direct_out, report)
PY

  echo "worktree_matches_nix_with_bracket_filenames ok"
}

build_verifies_input_override_provenance() {
  # Not a Git repository: a path: input hashes .git too, and Git tools can write
  # there long after a commit.
  local stable_src="$TMP_ROOT/stable-src"
  mkdir -p "$stable_src"
  cat > "$stable_src/default.nix" <<EOF
{ localSystem ? { }, system ? (localSystem.system or "$SYSTEM"), config ? {} }:
let
  content = "stable-pkg";
  drv = builtins.derivation {
    name = "hello-from-stable";
    inherit system;
    builder = "builtin:fetchurl";
    url = "file://\${builtins.toFile "hello-from-stable-src" content}";
    outputHashMode = "flat";
    outputHashAlgo = "sha256";
    outputHash = builtins.hashString "sha256" content;
    executable = false;
    unpack = false;
  };
in {
  hello = drv // {
    type = "derivation";
    version = "9.9.9-stable";
  };
}
EOF
  local dir="$TMP_ROOT/input-provenance"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs.url = "path:$NIXPKGS_PATH";
    stable = {
      url = "path:$stable_src";
      flake = false;
    };
    nfu.url = "path:$REPO_SOURCE";
  };

  outputs = { nixpkgs, nfu, ... }@inputs:
    let
      pkgsWithOverlay = import nixpkgs {
        system = "$SYSTEM";
        overlays = [
          (nfu.lib.mkOverlay {
            inherit inputs;
            lockFile = ./nfu.lock;
            target = "withOverlay";
          })
        ];
      };
      pkgsWithoutOverlay = import nixpkgs { system = "$SYSTEM"; };
    in {
      nfu = import ./nfu.nix;
      nixosConfigurations.withOverlay = {
        pkgs = pkgsWithOverlay;
        config.system.build.toplevel = pkgsWithOverlay.hello;
      };
      nixosConfigurations.withoutOverlay = {
        pkgs = pkgsWithoutOverlay;
        config.system.build.toplevel = pkgsWithoutOverlay.hello;
      };
    };
}
EOF
  cat > "$dir/nfu.nix" <<'EOF'
let
  host = name: {
    attr = "nixosConfigurations.${name}";
    inputs.secondary = "stable";
    fallback.order = [
      "primary"
      "secondary"
    ];
    packages.include = [ "hello" ];
  };
in
{
  targets = {
    withOverlay = host "withOverlay";
    withoutOverlay = host "withoutOverlay";
  };
}
EOF
  cat > "$dir/nfu.lock" <<'EOF'
{
  "targets": {
    "withOverlay": {
      "overrides": {
        "hello": {
          "input": "stable",
          "detail": "",
          "reason": "cache-miss",
          "source": "input"
        }
      },
      "primary": "nixpkgs"
    },
    "withoutOverlay": {
      "overrides": {
        "hello": {
          "input": "stable",
          "detail": "",
          "reason": "cache-miss",
          "source": "input"
        }
      },
      "primary": "nixpkgs"
    }
  },
  "version": 1
}
EOF
  git -C "$dir" add flake.nix nfu.nix nfu.lock
  (cd "$dir" && nix --extra-experimental-features "nix-command flakes" flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: input provenance fixture"

  # Pre-realize the synthetic stable derivation so binary-only validation finds it in the store.
  (cd "$dir" && nix build --no-link --no-update-lock-file ".#nixosConfigurations.withOverlay.pkgs.hello") >/dev/null

  # 1. With mkOverlay applied, build validates and records source="input" with version="9.9.9-stable".
  local ok_json
  ok_json="$(cd "$dir" && "$NFU_BIN" build --target withOverlay --json)"
  python3 - "$ok_json" "$dir/.git/nfu/history.jsonl" <<'PY'
import json, sys
report = json.loads(sys.argv[1])
assert report["phase"] == "validated", report
with open(sys.argv[2], "r", encoding="utf-8") as fh:
    rec = json.loads(fh.read().strip().splitlines()[-1])
assert rec["packages"]["hello"]["source"] == "input", rec
assert rec["packages"]["hello"]["input"] == "stable", rec
assert rec["packages"]["hello"]["version"] == "9.9.9-stable", rec
PY

  # 2. Without mkOverlay, build must reject primary fallback spoofing without writing history or out-link.
  local history_before
  history_before="$(cat "$dir/.git/nfu/history.jsonl")"
  local bad_stderr="$TMP_ROOT/provenance-bad.stderr"
  set +e
  (cd "$dir" && "$NFU_BIN" build --target withoutOverlay --out-link "$dir/bad-result") >"$TMP_ROOT/provenance-bad.stdout" 2>"$bad_stderr"
  local rc=$?
  set -e
  if [ "$rc" -ne 1 ]; then
    echo "expected exit 1 when mkOverlay is missing, got $rc" >&2
    cat "$bad_stderr" >&2
    return 1
  fi
  if ! grep -q "mkOverlay" "$bad_stderr"; then
    echo "expected mkOverlay guidance in stderr, got:" >&2
    cat "$bad_stderr" >&2
    return 1
  fi
  test ! -e "$dir/bad-result"
  test "$(cat "$dir/.git/nfu/history.jsonl")" = "$history_before"

  echo "build_verifies_input_override_provenance ok"
}

auto_discovery_preserves_broken_primary_package_override() {
  local fallback="$1" submodules="${2:-}"
  local run="$fallback${submodules:+-$submodules}" git_primary=1
  if [ "$fallback" = last_known_good ] && [ -z "$submodules" ]; then
    git_primary=
  fi
  # Sources used as path: inputs are plain directories: their hash covers .git,
  # where Git tools can write long after a commit.
  local stable_src="$TMP_ROOT/$run-auto-broken-stable"
  mkdir -p "$stable_src"
  cat > "$stable_src/default.nix" <<'EOF'
{ localSystem ? { }, system ? (localSystem.system or "x86_64-linux"), config ? {}, overlays ? [] }:
let
  content = "stable-pkg";
  drv = builtins.derivation {
    name = "hello-auto-stable";
    inherit system;
    builder = "builtin:fetchurl";
    url = "file://${builtins.toFile "hello-auto-stable-src" content}";
    outputHashMode = "flat";
    outputHashAlgo = "sha256";
    outputHash = builtins.hashString "sha256" content;
    executable = false;
    unpack = false;
  };
  base = {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    hello = drv // {
      type = "derivation";
      version = "9.9.9-stable";
      meta = {
        mainProgram = "hello";
        position = "${./.}/default.nix:17";
        unfree = false;
      };
    };
    extend = overlay: import ./. { inherit system config; overlays = overlays ++ [ overlay ]; };
  };
in
builtins.foldl' (acc: ov: acc // (ov acc acc)) base overlays
EOF
  local primary_src="$TMP_ROOT/$run-auto-broken-primary"
  mkdir -p "$primary_src"
  cat > "$primary_src/default.nix" <<'EOF'
{ localSystem ? { }, system ? (localSystem.system or "x86_64-linux"), config ? {}, overlays ? [] }:
let
  content = "primary-pkg";
  drv = builtins.derivation {
    name = "hello-auto-primary";
    inherit system;
    builder = "builtin:fetchurl";
    url = "file://${builtins.toFile "hello-auto-primary-src" content}";
    outputHashMode = "flat";
    outputHashAlgo = "sha256";
    outputHash = builtins.hashString "sha256" content;
    executable = false;
    unpack = false;
  };
  base = {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    hello = drv // {
      type = "derivation";
      version = "1.0.0-primary";
      meta = {
        mainProgram = "hello";
        position = "${./.}/default.nix:17";
        unfree = false;
      };
    };
    extend = overlay: import ./. { inherit system config; overlays = overlays ++ [ overlay ]; };
  };
in
builtins.foldl' (acc: ov: acc // (ov acc acc)) base overlays
EOF
  local primary_url="path:$primary_src"
  if [ -n "$git_primary" ]; then
    primary_url="git+file://$primary_src"
    git -C "$primary_src" init -q -b main
    if [ -n "$submodules" ]; then
      primary_url+="?submodules=1"
      init_git_repo "$TMP_ROOT/$run-part"
      echo part > "$TMP_ROOT/$run-part/part"
      git -C "$TMP_ROOT/$run-part" add part
      git -C "$TMP_ROOT/$run-part" commit -q -m "chore: part"
      git -C "$primary_src" -c protocol.file.allow=always submodule --quiet add "$TMP_ROOT/$run-part" part
    fi
    git -C "$primary_src" add default.nix
    git -C "$primary_src" -c user.name="Test User" -c user.email="test@example.com" \
      commit -q -m "chore: healthy primary nixpkgs"
  fi

  local dir="$TMP_ROOT/$run-auto-broken-repo"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs = {
    basePkgs.url = "path:$NIXPKGS_PATH";
    nixpkgs = {
      url = "$primary_url";
      flake = false;
    };
    stable = {
      url = "path:$stable_src";
      flake = false;
    };
    nfu = { url = "path:$REPO_ROOT/lib"; flake = false; };
  };

  outputs = { basePkgs, nixpkgs, nfu, ... }@inputs:
    let
      lib = basePkgs.lib;
      outerPkgs = import nixpkgs {
        localSystem.system = "$SYSTEM";
        overlays = [
          ((import nfu).mkOverlay {
            inherit inputs;
            lockFile = ./nfu.lock;
            target = "user";
          })
        ];
      };
      evalHm = lib.evalModules {
        specialArgs = { inherit inputs; };
        modules = [
          (
            { lib, pkgs, ... }:
            {
              options.home = {
                packages = lib.mkOption {
                  type = lib.types.listOf lib.types.unspecified;
                  default = [ ];
                };
                activationPackage = lib.mkOption {
                  type = lib.types.unspecified;
                  default = pkgs.hello;
                };
              };
              config._module.args.pkgs = outerPkgs;
              config.home.packages = [ pkgs.hello ];
            }
          )
        ];
      };
    in {
      nfu = import ./nfu.nix;
      homeConfigurations.user = evalHm // {
        pkgs = outerPkgs;
        activationPackage = evalHm.config.home.activationPackage;
      };
    };
}
EOF
  cat > "$dir/nfu.nix" <<'EOF'
{
  targets.user = {
    attr = "homeConfigurations.user";
    inputs.secondary = "stable";
    fallback.order = [
      "primary"
      "secondary"
    ];
    packages.mode = "auto";
  };
}
EOF
  printf '{\n  "targets": {},\n  "version": 1\n}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.nix nfu.lock
  (cd "$dir" && nix --extra-experimental-features "nix-command flakes" flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: initial auto-discovery home target"

  if [ "$fallback" = last_known_good ]; then
    sed -i.bak 's/^      "secondary"$/      "last_known_good"/;s/packages.mode = "auto";/packages.include = [ "hello" ];/' "$dir/nfu.nix"
    nix build --no-link --file "$primary_src/default.nix" --argstr system "$SYSTEM" hello
    (cd "$dir" && "$NFU_BIN" build --json) >/dev/null
  fi
  if [ -z "$git_primary" ]; then
    # Keep the approved path immutable while refreshing to a different tree.
    primary_src="$TMP_ROOT/broken-replacement"
    mkdir -p "$primary_src"
    sed -i.bak "s|path:$TMP_ROOT/$run-auto-broken-primary|path:$primary_src|" "$dir/flake.nix"
  fi

  # Break hello on primary by throwing during drvPath evaluation, mirroring a broken upstream derivation.
  cat > "$primary_src/default.nix" <<'EOF'
{ localSystem ? { }, system ? (localSystem.system or "x86_64-linux"), config ? {}, overlays ? [] }:
let
  base = {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    hello = {
      type = "derivation";
      drvPath = throw "broken on primary";
      version = "1.0.0-primary";
      meta = {
        mainProgram = "hello";
        position = "${./.}/default.nix:7";
        unfree = false;
      };
    };
    extend = overlay: import ./. { inherit system config; overlays = overlays ++ [ overlay ]; };
  };
in
builtins.foldl' (acc: ov: acc // (ov acc acc)) base overlays
EOF
  if [ -n "$git_primary" ]; then
    git -C "$primary_src" add default.nix
    git -C "$primary_src" -c user.name="Test User" -c user.email="test@example.com" \
      commit -q -m "chore: break hello on primary"
  fi

  # Pre-realize the synthetic stable derivation so build validation can succeed offline.
  local stable_drv_out
  stable_drv_out="$(nix build --no-link --print-out-paths --file "$stable_src/default.nix" --argstr system "$SYSTEM" hello)"
  test -n "$stable_drv_out"

  local update_json
  update_json="$(cd "$dir" && "$NFU_BIN" update --json)"
  python3 - "$update_json" "$dir/nfu.lock" "$fallback" "$submodules" <<'PY'
import json, sys
upd = json.loads(sys.argv[1])
assert upd["phase"] == "prepared", upd
with open(sys.argv[2], "r", encoding="utf-8") as fh:
    lock = json.load(fh)
hello = lock["targets"]["user"]["overrides"]["hello"]
if sys.argv[3] == "last_known_good":
    assert hello["source"] == "last-known-good", lock
    if sys.argv[4]:
        # narHash covers the files of the submodule.
        assert hello["locked"]["submodules"] is True, lock
    else:
        assert hello["locked"]["path"].endswith("-auto-broken-primary"), lock
else:
    assert hello["source"] == "input" and hello["input"] == "stable", lock
assert hello["reason"] == "eval-failure", lock
PY

  local build_json
  build_json="$(cd "$dir" && "$NFU_BIN" build --json)"
  python3 - "$build_json" <<'PY'
import json, sys
bld = json.loads(sys.argv[1])
assert bld["phase"] == "validated", bld
PY

  if [ "$fallback" = last_known_good ]; then
    echo "$run ok"
    return
  fi

  (cd "$dir" && "$NFU_BIN" update --locked --json) > /dev/null
  python3 - "$dir/nfu.lock" <<'PY2'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    assert json.load(fh)["targets"]["user"]["overrides"]["hello"]["input"] == "stable"
PY2
  # A complete discovery after removing hello must retire the active override.
  sed -i.bak 's/packages = \[ pkgs.hello \]/packages = [ ]/;s/default = pkgs.hello;/default = (import inputs.stable { }).hello;/' "$dir/flake.nix"
  local removed_json
  removed_json="$(cd "$dir" && "$NFU_BIN" update --locked --json)"
  python3 - "$dir/nfu.lock" "$removed_json" <<'PY2'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    assert json.load(fh)["targets"] == {}
removed, = json.loads(sys.argv[2])["targets"]["user"]["transitions"]
assert removed["kind"] == "removed", removed
assert removed["reason"] == "override removed (not in managed package list)", removed
PY2
  echo "auto discovery with $fallback ok"
}

auto_discovery_requires_package_coverage() (
  export NIX_CONFIG="${NIX_CONFIG:-}
substituters =
extra-substituters =
fallback = false"
  local unique source
  unique="$(basename "$TMP_ROOT")"
  local primary="$TMP_ROOT/coverage-primary" stable="$TMP_ROOT/coverage-stable"
  local dir="$TMP_ROOT/coverage"
  mkdir -p "$primary" "$stable"
  for source in primary stable; do
    local source_dir="$TMP_ROOT/coverage-$source"
    cat > "$source_dir/default.nix" <<EOF
{ localSystem ? { }, system ? (localSystem.system or "$SYSTEM"), config ? { }, overlays ? [ ] }:
let
  mkApp = pname:
    let content = "$unique-$source-" + pname;
    in builtins.derivation {
      name = content;
      inherit system;
      builder = "builtin:fetchurl";
      url = "file://\${builtins.toFile content content}";
      outputHashMode = "flat";
      outputHashAlgo = "sha256";
      outputHash = builtins.hashString "sha256" content;
      executable = false;
      unpack = false;
    } // {
      version = "1.0-$source";
      meta = {
        mainProgram = pname;
        position = "\${./.}/default.nix:1";
      };
    };
  base = {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    healthy = mkApp "healthy";
    hello = mkApp "hello";
    extend = overlay: import ./. { inherit system config; overlays = overlays ++ [ overlay ]; };
  };
in builtins.foldl' (acc: overlay: acc // (overlay acc acc)) base overlays
EOF
  done
  nix build --no-link --file "$primary/default.nix" healthy
  nix build --no-link --file "$stable/default.nix" hello

  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs = { url = "path:$primary"; flake = false; };
  inputs.stable = { url = "path:$stable"; flake = false; };
  inputs.nfu = { url = "path:$REPO_ROOT/lib"; flake = false; };

  outputs = { nixpkgs, nfu, ... }@inputs:
    let
      pkgs = import nixpkgs {
        overlays = [ ((import nfu).mkOverlay { inherit inputs; lockFile = ./nfu.lock; target = "user"; }) ];
      };
      breakMode = import ./broken.nix;
      mkTarget = pkgs: {
        inherit pkgs;
        _module.specialArgs = { inherit inputs; };
        config.home.packages = [
          pkgs.healthy
          (if breakMode == "always" || (breakMode == "primary" && pkgs.hello.version == "1.0-primary") then
            pkgs.hello // {
              meta = pkgs.hello.meta // { position = throw "hello meta.position unavailable"; };
            }
          else pkgs.hello)
        ];
        activationPackage = pkgs.hello;
        extendModules = { modules }:
          let tagged = (builtins.head modules) { lib.mkForce = x: x; };
          in mkTarget tagged._module.args.pkgs;
      };
    in {
      nfu = import ./nfu.nix;
      homeConfigurations.user = mkTarget pkgs;
    };
}
EOF
  cat > "$dir/nfu.nix" <<'EOF'
{
  targets.user = {
    attr = "homeConfigurations.user";
    inputs.secondary = "stable";
    fallback.order = [
      "primary"
      "secondary"
    ];
    packages.mode = "auto";
  };
}
EOF
  printf '"off"\n' > "$dir/broken.nix"
  printf '{"version":1,"targets":{}}\n' > "$dir/nfu.lock"
  cp "$dir/nfu.lock" "$TMP_ROOT/coverage-empty.lock"
  git -C "$dir" add flake.nix nfu.nix nfu.lock broken.nix
  (cd "$dir" && nix flake lock)
  git -C "$dir" add flake.lock
  git -C "$dir" commit -qm "test: set up automatic package coverage"

  (cd "$dir" && "$NFU_BIN" update --locked --json) > /dev/null
  cp "$dir/nfu.lock" "$TMP_ROOT/coverage-stable.lock"
  python3 - "$dir/nfu.lock" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    hello = json.load(fh)["targets"]["user"]["overrides"]["hello"]
    assert hello["input"] == "stable", hello
PY
  (cd "$dir" && "$NFU_BIN" build --json --out-link result) > /dev/null
  local history="$dir/.git/nfu/history.jsonl"
  cp "$history" "$TMP_ROOT/coverage-history"
  cp "$dir/flake.lock" "$TMP_ROOT/coverage-flake.lock"
  # With the override applied, the baseline first filters hello as non-primary.
  # In the second run, the baseline itself reports the metadata failure.
  local mode
  for mode in primary always; do
    printf '"%s"\n' "$mode" > "$dir/broken.nix"
    (cd "$dir" && "$NFU_BIN" update --locked --json) > /dev/null
    cmp "$dir/nfu.lock" "$TMP_ROOT/coverage-stable.lock"
    cmp "$dir/flake.lock" "$TMP_ROOT/coverage-flake.lock"
    cmp "$history" "$TMP_ROOT/coverage-history"
  done
  (cd "$dir" && "$NFU_BIN" build --json) > /dev/null
  python3 - "$history" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    packages = json.loads(fh.readlines()[-1])["packages"]
assert set(packages) == {"healthy", "hello"}, packages
assert packages["healthy"]["source"] == "primary", packages
assert packages["hello"]["source"] == "input", packages
assert packages["hello"]["version"] == "1.0-stable", packages
assert packages["hello"]["locked"]["path"].endswith("coverage-stable"), packages
PY

  cp "$history" "$TMP_ROOT/coverage-history"
  cp "$TMP_ROOT/coverage-empty.lock" "$dir/nfu.lock"
  local previous_link
  previous_link="$(readlink "$dir/result")"
  for mode in explicit auto; do
    local rc=0
    if [ "$mode" = explicit ]; then
      cp "$dir/nfu.nix" "$TMP_ROOT/coverage-auto.nix"
      sed -i.bak 's/packages.mode = "auto";/packages.include = [ "hello" ];/' "$dir/nfu.nix"
    else
      cp "$TMP_ROOT/coverage-auto.nix" "$dir/nfu.nix"
    fi
    (cd "$dir" && "$NFU_BIN" build --json --out-link result) > "$TMP_ROOT/coverage-report" 2> "$TMP_ROOT/coverage-error" || rc=$?
    if [ "$rc" -ne 4 ] ||
      ! grep -q '"kind": "no-acceptable-source"' "$TMP_ROOT/coverage-report" ||
      ! grep -q "binary required for package 'hello'" "$TMP_ROOT/coverage-error"; then
      echo "expected $mode build to reject missing hello binary, got exit $rc" >&2
      cat "$TMP_ROOT/coverage-error" >&2
      return 1
    fi
    cmp "$dir/nfu.lock" "$TMP_ROOT/coverage-empty.lock"
    cmp "$dir/flake.lock" "$TMP_ROOT/coverage-flake.lock"
    cmp "$history" "$TMP_ROOT/coverage-history"
    test "$(readlink "$dir/result")" = "$previous_link"
  done

  echo "auto_discovery_requires_package_coverage ok"
)

release_cache_requires_local_substitution_and_remote_closure() (
  local cache_root="$TMP_ROOT/release-cache-test"
  mkdir -p "$cache_root/store" "$cache_root/xdg" "$cache_root/cache"
  export XDG_CACHE_HOME="$cache_root/xdg"
  export NIX_CONFIG="store = local?root=$cache_root/store
require-sigs = false
experimental-features = nix-command flakes
substituters =
extra-substituters ="

  local unique
  unique="$(basename "$TMP_ROOT")"
  local primary="$cache_root/primary"
  local release="$cache_root/release"
  local dir="$cache_root/repo"
  mkdir -p "$primary" "$release"

  local rev_a rev_b
  rev_a="$(printf 'a%.0s' $(seq 1 40))"
  rev_b="$(printf 'b%.0s' $(seq 1 40))"

  for pair in "primary:primary" "release:release"; do
    local name="${pair%%:*}"
    local src_dir="$cache_root/$name"
    cat > "$src_dir/default.nix" <<EOF
{ localSystem ? { }, system ? (localSystem.system or "$SYSTEM"), config ? { }, overlays ? [ ] }:
let
  content = "$unique-cache-$name-hello";
  drv = builtins.derivation {
    name = "hello-$name";
    inherit system;
    builder = "builtin:fetchurl";
    url = "file://\${builtins.toFile "hello-$name-src" content}";
    outputHashMode = "flat";
    outputHashAlgo = "sha256";
    outputHash = builtins.hashString "sha256" content;
    executable = false;
    unpack = false;
  };
  base = {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    hello = drv // {
      type = "derivation";
      version = "1.0-$name";
    };
    extend = overlay: import ./. { inherit system config; overlays = overlays ++ [ overlay ]; };
  };
in builtins.foldl' (acc: overlay: acc // (overlay acc acc)) base overlays
EOF
  done

  local primary_nar release_nar nfu_nar
  primary_nar="$(nix hash path "$primary")"
  release_nar="$(nix hash path "$release")"
  nfu_nar="$(nix hash path "$REPO_ROOT/lib")"

  # Populate the test cache with release's hello, then delete it from the local store.
  local release_out
  release_out="$(nix build --no-link --print-out-paths --file "$release/default.nix" --argstr system "$SYSTEM" hello)"
  nix copy --to "file://$cache_root/cache" "$release_out"
  nix store delete "$release_out"

  local server_log="$cache_root/http.log"
  local port_file="$cache_root/port"
  local server_pid=""
  cleanup_cache_server() {
    if [ -n "$server_pid" ]; then
      kill "$server_pid" 2>/dev/null || true
      wait "$server_pid" 2>/dev/null || true
    fi
  }
  trap cleanup_cache_server EXIT

  python3 - "$cache_root/cache" "$port_file" "$server_log" <<'PY' &
import functools, http.server, os, socketserver, sys

root, port_file, log_path = sys.argv[1], sys.argv[2], sys.argv[3]

class LoggingHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        with open(log_path, "a", encoding="utf-8") as fh:
            fh.write(f"{self.command} {self.path}\n")

handler = functools.partial(LoggingHandler, directory=root)
with socketserver.TCPServer(("127.0.0.1", 0), handler) as httpd:
    with open(port_file, "w", encoding="utf-8") as fh:
        fh.write(str(httpd.server_address[1]))
    httpd.serve_forever()
PY
  server_pid=$!

  local waited=0
  while [ ! -s "$port_file" ]; do
    sleep 0.05
    waited=$((waited + 1))
    if [ "$waited" -ge 100 ]; then
      echo "cache test HTTP server failed to start" >&2
      return 1
    fi
  done
  local port cache_url
  port="$(cat "$port_file")"
  cache_url="http://127.0.0.1:$port"

  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs = {
      url = "github:NixOS/nixpkgs/nixos-unstable";
      flake = false;
    };
    primaryLocal = {
      url = "path:$primary";
      flake = false;
    };
    releaseLocal = {
      url = "path:$release";
      flake = false;
    };
    nfu = {
      url = "path:$REPO_ROOT/lib";
      flake = false;
    };
  };

  outputs = { primaryLocal, releaseLocal, nfu, ... }@inputs:
    let
      pkgs = import primaryLocal {
        localSystem.system = "$SYSTEM";
        overlays = [
          ((import nfu).mkOverlay {
            inherit inputs;
            lockFile = ./nfu.lock;
            target = "host";
            fetchTree =
              locked:
              if (locked.rev or null) == "$rev_b" then
                releaseLocal
              else
                builtins.fetchTree locked;
          })
        ];
      };
    in {
      nfu = import ./nfu.nix;
      nixosConfigurations.host = {
        inherit pkgs;
        config.system.build.toplevel = pkgs.hello;
      };
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.host = {
    attr = "nixosConfigurations.host";
    fallback.order = [
      "primary"
      "cache:$cache_url"
    ];
    packages.include = [ "hello" ];
  };
}
EOF
  python3 - "$dir/flake.lock" "$dir/nfu.lock" "$dir/.git/nfu/release-cache.json" "$rev_a" "$primary_nar" "$rev_b" "$release_nar" "$REPO_ROOT/lib" "$nfu_nar" "$primary" "$release" <<'PY'
import json, os, sys

flake_path, nfu_path, cache_path, rev_a, nar_a, rev_b, nar_b, nfu_lib_dir, nfu_nar, primary_dir, release_dir = sys.argv[1:]
flake = {
    "nodes": {
        "nfu": {
            "flake": False,
            "locked": {
                "narHash": nfu_nar,
                "path": nfu_lib_dir,
                "type": "path",
            },
            "original": {
                "path": nfu_lib_dir,
                "type": "path",
            },
        },
        "nixpkgs": {
            "flake": False,
            "locked": {
                "type": "github",
                "owner": "NixOS",
                "repo": "nixpkgs",
                "rev": rev_a,
                "narHash": nar_a,
            },
            "original": {
                "type": "github",
                "owner": "NixOS",
                "repo": "nixpkgs",
                "ref": "nixos-unstable",
            },
        },
        "primaryLocal": {
            "flake": False,
            "locked": {
                "narHash": nar_a,
                "path": primary_dir,
                "type": "path",
            },
            "original": {
                "path": primary_dir,
                "type": "path",
            },
        },
        "releaseLocal": {
            "flake": False,
            "locked": {
                "narHash": nar_b,
                "path": release_dir,
                "type": "path",
            },
            "original": {
                "path": release_dir,
                "type": "path",
            },
        },
        "root": {
            "inputs": {
                "nfu": "nfu",
                "nixpkgs": "nixpkgs",
                "primaryLocal": "primaryLocal",
                "releaseLocal": "releaseLocal",
            }
        },
    },
    "root": "root",
    "version": 7,
}
with open(flake_path, "w", encoding="utf-8") as fh:
    json.dump(flake, fh, indent=2)
    fh.write("\n")

with open(nfu_path, "w", encoding="utf-8") as fh:
    json.dump({"targets": {}, "version": 1}, fh, indent=2)
    fh.write("\n")

os.makedirs(os.path.dirname(cache_path), exist_ok=True)
prefix_a = f"nixos/unstable/nixos-26.05pre100001.{rev_a[:12]}/"
prefix_b = f"nixos/unstable/nixos-26.05pre100000.{rev_b[:12]}/"
release_cache = {
    "version": 1,
    "channels": {
        "nixos-unstable": {
            "prefix": "nixos/unstable/",
            "entries": [prefix_a, prefix_b],
            "revisions": {
                prefix_a: rev_a,
                prefix_b: rev_b,
            },
        }
    },
    "pinned": {
        rev_b: {
            "type": "github",
            "owner": "NixOS",
            "repo": "nixpkgs",
            "rev": rev_b,
            "narHash": nar_b,
        }
    },
}
with open(cache_path, "w", encoding="utf-8") as fh:
    json.dump(release_cache, fh, indent=2)
PY

  git -C "$dir" add flake.nix flake.lock nfu.nix nfu.lock
  git -C "$dir" commit -q -m "chore: release cache test fixture"

  cp "$dir/flake.lock" "$cache_root/flake.lock.before"
  cp "$dir/nfu.lock" "$cache_root/nfu.lock.before"
  : > "$server_log"

  # 1. Without the test cache in substituters, Nix's local plan requires a build -> skips remote query.
  local skip_stderr="$cache_root/skip.stderr"
  local rc=0
  (cd "$dir" && "$NFU_BIN" update --locked -v) > /dev/null 2> "$skip_stderr" || rc=$?
  if [ "$rc" -ne 4 ]; then
    echo "expected exit 4 without test cache substituter, got $rc" >&2
    cat "$skip_stderr" >&2
    return 1
  fi
  if ! grep -q "requires local build" "$skip_stderr" || ! grep -q "skipped remote cache query ($cache_url)" "$skip_stderr"; then
    echo "expected skipped remote cache explanation on stderr, got:" >&2
    cat "$skip_stderr" >&2
    return 1
  fi
  if grep -q "missing transitive closure" "$skip_stderr"; then
    echo "must not report missing transitive closure when remote query was skipped" >&2
    cat "$skip_stderr" >&2
    return 1
  fi
  if [ -s "$server_log" ]; then
    echo "expected zero HTTP requests when local plan requires build, got:" >&2
    cat "$server_log" >&2
    return 1
  fi
  cmp "$dir/flake.lock" "$cache_root/flake.lock.before"
  cmp "$dir/nfu.lock" "$cache_root/nfu.lock.before"

  # 2. With the test cache in substituters, local plan substitutes and remote closure query succeeds.
  export NIX_CONFIG="store = local?root=$cache_root/store
require-sigs = false
experimental-features = nix-command flakes
substituters = $cache_url
extra-substituters ="

  local ok_stderr="$cache_root/ok.stderr"
  (cd "$dir" && "$NFU_BIN" update --locked -v --json) > "$cache_root/update.json" 2> "$ok_stderr"
  if [ ! -s "$server_log" ]; then
    echo "expected HTTP cache requests when substituter is enabled" >&2
    return 1
  fi
  python3 - "$dir/nfu.lock" "$rev_b" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    lock = json.load(fh)
hello = lock["targets"]["host"]["overrides"]["hello"]
assert hello["source"] == "release", lock
assert hello["locked"]["rev"] == sys.argv[2], lock
PY

  (cd "$dir" && "$NFU_BIN" build --json) > "$cache_root/build.json"
  python3 - "$dir/.git/nfu/history.jsonl" "$rev_b" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    rec = json.loads(fh.read().splitlines()[-1])
hello = rec["packages"]["hello"]
assert hello["source"] == "release", rec
assert hello["locked"]["rev"] == sys.argv[2], rec
PY

  echo "release_cache_requires_local_substitution_and_remote_closure ok"
)

retried_downloads_pass_and_failed_caches_abort() (
  local root="$TMP_ROOT/flaky-cache"
  local source="$root/primary" dir="$root/repo"
  mkdir -p "$source" "$root/cache"
  local settings="require-sigs = false
experimental-features = nix-command flakes
extra-substituters =
download-attempts = 2
narinfo-cache-positive-ttl = 0
narinfo-cache-negative-ttl = 0"
  export XDG_CACHE_HOME="$root/xdg-setup"
  export NIX_CONFIG="$settings
store = local?root=$root/store
substituters ="

  cat > "$source/default.nix" <<EOF
{ localSystem ? { }, system ? (localSystem.system or "$SYSTEM"), config ? { }, overlays ? [ ] }:
let
  content = "$(basename "$TMP_ROOT")-flaky";
  base = {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    hello = builtins.derivation {
      name = "hello-flaky";
      inherit system;
      builder = "builtin:fetchurl";
      url = "file://\${builtins.toFile "hello-flaky-src" content}";
      outputHashMode = "flat";
      outputHashAlgo = "sha256";
      outputHash = builtins.hashString "sha256" content;
      executable = false;
      unpack = false;
    } // {
      version = "1.0";
    };
    extend = overlay: import ./. { inherit system config; overlays = overlays ++ [ overlay ]; };
  };
in builtins.foldl' (acc: overlay: acc // (overlay acc acc)) base overlays
EOF
  # Not `out`: `nix develop` exports that name, so the local would be exported
  # too, and Nix keeps a path alive while it is in a process's environment.
  local hello_path
  hello_path="$(nix build --no-link --print-out-paths --file "$source/default.nix" --argstr system "$SYSTEM" hello)"
  nix copy --to "file://$root/cache" "$hello_path"
  nix store delete "$hello_path"

  local server_pid=""
  cleanup_flaky_server() {
    if [ -n "$server_pid" ]; then
      kill "$server_pid" 2>/dev/null || true
      wait "$server_pid" 2>/dev/null || true
    fi
  }
  trap cleanup_flaky_server EXIT

  # Every other request for a path gets a 503, and every request does once
  # the "down" file exists.
  python3 - "$root" <<'PY' &
import collections, functools, http.server, os, sys

root = sys.argv[1]
seen = collections.Counter()

class Flaky(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        seen[self.path] += 1
        if os.path.exists(os.path.join(root, "down")) or seen[self.path] % 2 == 1:
            with open(os.path.join(root, "http.log"), "a", encoding="utf-8") as log:
                log.write(f"503 {self.path}\n")
            self.send_error(503)
            return
        super().do_GET()

    def log_message(self, *args):
        pass

handler = functools.partial(Flaky, directory=os.path.join(root, "cache"))
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
with open(os.path.join(root, "port.tmp"), "w", encoding="utf-8") as fh:
    fh.write(str(server.server_address[1]))
os.rename(os.path.join(root, "port.tmp"), os.path.join(root, "port"))
server.serve_forever()
PY
  server_pid=$!
  local waited=0
  while [ ! -s "$root/port" ]; do
    sleep 0.05
    waited=$((waited + 1))
    if [ "$waited" -ge 100 ]; then
      echo "flaky cache server failed to start" >&2
      return 1
    fi
  done
  settings="$settings
substituters = http://127.0.0.1:$(cat "$root/port")"

  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs = { url = "path:$source"; flake = false; };
  outputs = { nixpkgs, ... }:
    let pkgs = import nixpkgs { localSystem.system = "$SYSTEM"; };
    in {
      nfu = import ./nfu.nix;
      nixosConfigurations.host = {
        inherit pkgs;
        config.system.build.toplevel = pkgs.hello;
      };
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.host = {
    attr = "nixosConfigurations.host";
    fallback.order = [ "primary" ];
    packages.include = [ "hello" ];
  };
}
EOF
  printf '{\n  "targets": {},\n  "version": 1\n}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.nix nfu.lock
  (cd "$dir" && nix flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: flaky cache fixture"

  # A download that Nix retried and recovered is not a failure.
  export NIX_CONFIG="$settings
store = local?root=$root/store"
  (cd "$dir" && XDG_CACHE_HOME="$root/xdg-update" "$NFU_BIN" update) >/dev/null
  (cd "$dir" && XDG_CACHE_HOME="$root/xdg-build" "$NFU_BIN" build --json) >/dev/null
  grep -q '^503 /.*narinfo' "$root/http.log"
  grep -q '^503 /nar/' "$root/http.log"
  test -s "$dir/.git/nfu/history.jsonl"

  # A cache that never answers leaves Nix exiting 0, and nfu must stop.
  touch "$root/down"
  export NIX_CONFIG="$settings
store = local?root=$root/store-down"
  cp "$dir/flake.lock" "$root/flake.lock.before"
  cp "$dir/nfu.lock" "$root/nfu.lock.before"
  local rc=0
  (cd "$dir" && XDG_CACHE_HOME="$root/xdg-down" "$NFU_BIN" update --locked) >"$root/down.out" 2>&1 || rc=$?
  if [ "$rc" -ne 3 ] ||
    ! grep -q '^Classification: NetworkInconclusive' "$dir/.git/nfu/last-failure.log" ||
    ! grep -q '^Exit code: Some(0)' "$dir/.git/nfu/last-failure.log"; then
    echo "expected an inconclusive cache after exit 0, got exit $rc" >&2
    cat "$root/down.out" "$dir/.git/nfu/last-failure.log" >&2
    return 1
  fi
  cmp "$dir/flake.lock" "$root/flake.lock.before"
  cmp "$dir/nfu.lock" "$root/nfu.lock.before"

  echo "retried_downloads_pass_and_failed_caches_abort ok"
)

# p depends on q. q and r are cache misses on primary, so both take a fallback,
# and p would then have to be built against the fallback q.
update_refuses_overrides_that_rebuild_dependents() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local root="$TMP_ROOT/dependents" unique channel
  unique="$(date +%s%N)-$$"
  # Not Git repositories, as for any other path: input.
  for channel in primary stable; do
    mkdir -p "$root/$channel"
    cat > "$root/$channel/default.nix" <<EOF
{ localSystem ? { }, system ? (localSystem.system or "$SYSTEM"), config ? { }, overlays ? [ ] }:
let
  drv = pname: extra: builtins.derivation ({
    name = "$unique-$channel-\${pname}";
    inherit system;
    builder = "/bin/sh";
    args = [ "-c" "echo ok > \$out" ];
  } // extra) // { version = "1.0-$channel"; };
  base = self: {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    q = drv "q" { };
    r = drv "r" { };
    p = drv "p" { dep = self.q; };
  };
  self = builtins.foldl' (prev: overlay: prev // overlay self prev) (base self) overlays;
in self
EOF
  done
  nix build --no-link --file "$root/primary/default.nix" p r
  nix build --no-link --file "$root/stable/default.nix" q r
  nix store delete \
    "$(nix eval --raw --file "$root/primary/default.nix" q.outPath)" \
    "$(nix eval --raw --file "$root/primary/default.nix" r.outPath)" >/dev/null 2>&1

  local dir="$root/repo"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs = { url = "path:$root/primary"; flake = false; };
  inputs.stable = { url = "path:$root/stable"; flake = false; };
  inputs.nfu.url = "path:$REPO_SOURCE";
  outputs = { nixpkgs, nfu, ... }@inputs:
    let
      pkgs = import nixpkgs {
        overlays = [ (nfu.lib.mkOverlay { inherit inputs; lockFile = ./nfu.lock; target = "default"; }) ];
      };
    in {
      nfu = import ./nfu.nix;
      packages.$SYSTEM = { inherit (pkgs) p q r; default = pkgs.p; };
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.default = {
    attr = "packages.$SYSTEM.default";
    pkgsAttr = "packages.$SYSTEM";
    checks = false;
    inputs.secondary = "stable";
    fallback.order = [
      "primary"
      "secondary"
    ];
    packages = {
      include = [
        "p"
        "q"
        "r"
      ];
    };
  };
}
EOF
  printf '{"version":1,"targets":{}}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.nix nfu.lock
  (cd "$dir" && nix flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: dependents fixture"

  local args rc
  for args in "--dry-run" ""; do
    rc=0
    # shellcheck disable=SC2086
    (cd "$dir" && "$NFU_BIN" update $args) >"$root/update.log" 2>&1 || rc=$?
    if [ "$rc" -ne 4 ] || ! grep -qF "package 'p' would need a local build with the override of 'q' (stable) applied" "$root/update.log"; then
      echo "update $args should have refused to rebuild p, got exit $rc:" >&2
      cat "$root/update.log" >&2
      return 1
    fi
    grep -qF "stop managing 'p' or 'q'" "$root/update.log"
    git -C "$dir" diff --quiet
  done

  # One of the ways out that the message offers.
  sed -i 's/^    packages = {$/&\n      policy.p.allowLocalBuild = true;/' "$dir/nfu.nix"
  git -C "$dir" commit -q -am "chore: allow building p"
  (cd "$dir" && "$NFU_BIN" update && "$NFU_BIN" build) >"$root/update.log" 2>&1 || {
    cat "$root/update.log" >&2
    return 1
  }
  grep -qF '"r"' "$dir/nfu.lock"

  echo "update_refuses_overrides_that_rebuild_dependents ok"
)

# A lock in another format is refused; the command that the refusal prints is
# run as it is.
a_lock_from_another_version_is_replaced_by_the_printed_command() {
  local dir="$TMP_ROOT/other-lock" log="$TMP_ROOT/other-lock.log"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs = { url = "path:$NIXPKGS_PATH"; flake = false; };
  inputs.nfu = { url = "path:$REPO_ROOT/lib"; flake = false; };

  outputs = { nixpkgs, nfu, ... }@inputs:
    let
      pkgs = import nixpkgs {
        localSystem.system = "$SYSTEM";
        overlays = [ ((import nfu).mkOverlay { inherit inputs; lockFile = ./nfu.lock; target = "default"; }) ];
      };
    in {
      nfu = import ./nfu.nix;
      packages."$SYSTEM".default = pkgs.writeText "nfu-other-lock" "ok";
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.default = {
    attr = "packages.$SYSTEM.default";
    checks = false;
    fallback.enable = false;
  };
}
EOF
  printf '{"targets":{},"version":2}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.nix nfu.lock
  (cd "$dir" && nix --extra-experimental-features "nix-command flakes" flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: a lock of another version"

  local rc=0
  (cd "$dir" && "$NFU_BIN" update) >"$log" 2>&1 || rc=$?
  if [ "$rc" -ne 1 ] || ! grep -qF 'unsupported version 2' "$log" || ! grep -qF "nix flake update nfu" "$log"; then
    echo "update should have refused the lock, got exit $rc:" >&2
    cat "$log" >&2
    return 1
  fi
  git -C "$dir" diff --quiet

  # The flake's own evaluation refuses it too, and names the same ways out.
  if (cd "$dir" && nix eval --raw ".#packages.$SYSTEM.default.name") >"$log.nix" 2>&1; then
    echo "evaluation should have refused the lock" >&2
    return 1
  fi
  grep -qF "does not match this version of nfu" "$log.nix"

  local printed
  printed="$(sed -n 's/^  \(echo .*\)$/\1/p' "$log")"
  if [ -z "$printed" ]; then
    echo "no command to run in:" >&2
    cat "$log" >&2
    return 1
  fi
  (cd "$dir" && PATH="$(dirname "$NFU_BIN"):$PATH" bash -c "$printed") >"$log" 2>&1 || {
    echo "the printed command failed: $printed" >&2
    cat "$log" >&2
    return 1
  }
  grep -qF '"targets"' "$dir/nfu.lock"
  if grep -qF '"version":2' "$dir/nfu.lock"; then
    echo "the refused lock is still there" >&2
    return 1
  fi
  (cd "$dir" && "$NFU_BIN" build) >"$log" 2>&1 || {
    cat "$log" >&2
    return 1
  }

  echo "a_lock_from_another_version_is_replaced_by_the_printed_command ok"
}

# Two targets share flake.lock. Only one needs an override, and a change of its
# overrides leaves the validation of the other alone.
two_targets_share_pins_and_keep_their_own_validation() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local root="$TMP_ROOT/two-targets" unique channel
  unique="$(date +%s%N)-$$"
  for channel in primary stable; do
    mkdir -p "$root/$channel"
    cat > "$root/$channel/default.nix" <<EOF
{ localSystem ? { }, system ? (localSystem.system or "$SYSTEM"), config ? { }, overlays ? [ ] }:
let
  drv = pname: builtins.derivation {
    name = "$unique-$channel-\${pname}";
    inherit system;
    builder = "/bin/sh";
    args = [ "-c" "echo ok > \$out" ];
  } // { version = "1.0-$channel"; };
  base = self: {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    a = drv "a";
    b = drv "b";
  };
  self = builtins.foldl' (prev: overlay: prev // overlay self prev) (base self) overlays;
in self
EOF
  done
  # The primary 'a' is the only package that has to be built.
  nix build --no-link --file "$root/primary/default.nix" b
  nix build --no-link --file "$root/stable/default.nix" a

  local dir="$root/repo"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs = { url = "path:$root/primary"; flake = false; };
  inputs.stable = { url = "path:$root/stable"; flake = false; };
  inputs.nfu = { url = "path:$REPO_ROOT/lib"; flake = false; };

  outputs = { nixpkgs, nfu, ... }@inputs:
    let
      pkgsFor = target: import nixpkgs {
        overlays = [
          # The laptop uses another package under the name 'a'.
          (_: prev: if target == "laptop" then { a = prev.b; } else { })
          ((import nfu).mkOverlay { inherit inputs target; lockFile = ./nfu.lock; })
        ];
      };
    in {
      nfu = import ./nfu.nix;
      legacyPackages.$SYSTEM = { desktop = pkgsFor "desktop"; laptop = pkgsFor "laptop"; };
      packages.$SYSTEM = { desktop = (pkgsFor "desktop").a; laptop = (pkgsFor "laptop").a; };
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
let
  target = name: {
    attr = "packages.$SYSTEM.\${name}";
    pkgsAttr = "legacyPackages.$SYSTEM.\${name}";
    checks = false;
    inputs.secondary = "stable";
    fallback.order = [
      "primary"
      "secondary"
    ];
    packages.include = [ "a" ];
  };
in
{
  targets = {
    desktop = target "desktop";
    laptop = target "laptop";
  };
}
EOF
  printf '{"targets":{},"version":1}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.nix nfu.lock
  (cd "$dir" && nix flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: two targets"

  (cd "$dir" && "$NFU_BIN" update --json) > "$root/update.json"
  python3 - "$root/update.json" "$dir/nfu.lock" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    report = json.load(fh)
assert sorted(report["targets"]) == ["desktop", "laptop"], report
assert report["targets"]["desktop"]["activeOverrides"]["a"]["input"] == "stable", report
assert report["targets"]["laptop"]["activeOverrides"] == {}, report
with open(sys.argv[2], encoding="utf-8") as fh:
    assert list(json.load(fh)["targets"]) == ["desktop"]
PY

  local target
  for target in desktop laptop; do
    (cd "$dir" && "$NFU_BIN" build --target "$target") >"$root/build.log" 2>&1 || {
      cat "$root/build.log" >&2
      return 1
    }
  done
  status_of() {
    (cd "$dir" && "$NFU_BIN" status --target "$1" --json) |
      python3 -c 'import json, sys; print(json.load(sys.stdin)["lockPairStatus"])'
  }
  [ "$(status_of desktop) $(status_of laptop)" = "validated validated" ]

  # Once the primary 'a' is in the store, only the desktop's override goes.
  nix build --no-link --file "$root/primary/default.nix" a
  cp "$dir/flake.lock" "$root/flake.lock.before"
  (cd "$dir" && "$NFU_BIN" update --locked --target desktop) >"$root/update.log" 2>&1 || {
    cat "$root/update.log" >&2
    return 1
  }
  cmp "$dir/flake.lock" "$root/flake.lock.before"
  python3 - "$dir/nfu.lock" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    assert json.load(fh)["targets"] == {}
PY
  [ "$(status_of desktop) $(status_of laptop)" = "pending validated" ]

  echo "two_targets_share_pins_and_keep_their_own_validation ok"
)

# A package that does not evaluate falls back, whether tryEval can catch its
# error (a throw, as for a broken package) or not (a type error).
packages_that_do_not_evaluate_fall_back() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local root="$TMP_ROOT/unevaluable" unique channel typed picky
  unique="$(date +%s%N)-$$"
  for channel in primary stable; do
    mkdir -p "$root/$channel"
    if [ "$channel" = primary ]; then
      # Called with an argument that it does not take.
      typed='({ }: drv "typed") { unexpected = 1; }'
      picky='drv "picky"'
    else
      typed='drv "typed"'
      picky='throw "picky is broken here"'
    fi
    cat > "$root/$channel/default.nix" <<EOF
{ localSystem ? { }, system ? (localSystem.system or "$SYSTEM"), config ? { }, overlays ? [ ] }:
let
  drv = pname: builtins.derivation {
    name = "$unique-$channel-\${pname}";
    inherit system;
    builder = "/bin/sh";
    args = [ "-c" "echo ok > \\\$out" ];
  } // { version = "1.0-$channel"; };
  base = self: {
    path = ./.;
    stdenv.hostPlatform.system = system;
    inherit config;
    good = drv "good";
    typed = $typed;
    picky = $picky;
  };
  self = builtins.foldl' (prev: overlay: prev // overlay self prev) (base self) overlays;
in self
EOF
  done
  # The primary 'picky' has to be built; the others are in the store.
  nix build --no-link --file "$root/primary/default.nix" good
  nix build --no-link --file "$root/stable/default.nix" typed

  local dir="$root/repo"
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.nixpkgs = { url = "path:$root/primary"; flake = false; };
  inputs.stable = { url = "path:$root/stable"; flake = false; };
  inputs.nfu = { url = "path:$REPO_ROOT/lib"; flake = false; };

  outputs = { nixpkgs, nfu, ... }@inputs:
    let
      pkgs = import nixpkgs {
        overlays = [ ((import nfu).mkOverlay { inherit inputs; target = "desktop"; lockFile = ./nfu.lock; }) ];
      };
    in {
      nfu = import ./nfu.nix;
      legacyPackages.$SYSTEM.desktop = pkgs;
      packages.$SYSTEM.desktop = pkgs.good;
    };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.desktop = {
    attr = "packages.$SYSTEM.desktop";
    pkgsAttr = "legacyPackages.$SYSTEM.desktop";
    checks = false;
    inputs.secondary = "stable";
    fallback.order = [
      "primary"
      "secondary"
      "build"
    ];
    packages.include = [
      "good"
      "typed"
      "picky"
    ];
  };
}
EOF
  printf '{"targets":{},"version":1}\n' > "$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.nix nfu.lock
  (cd "$dir" && nix flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: packages that do not evaluate"

  (cd "$dir" && "$NFU_BIN" update --dry-run -v) > "$root/update.log" 2>&1 || {
    cat "$root/update.log" >&2
    return 1
  }
  (cd "$dir" && "$NFU_BIN" update --json) > "$root/update.json"
  python3 - "$root/update.json" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    report = json.load(fh)["targets"]["desktop"]
assert list(report["activeOverrides"]) == ["typed"], report
assert report["activeOverrides"]["typed"]["reason"] == "eval-failure", report
assert report["plannedLocalBuilds"] == ["picky"], report
PY
  # What Nix said about the throw reaches the user, and so does what it said
  # about the type error on the primary.
  if ! grep -q "picky is broken here" "$root/update.log" ||
    ! grep -q "primary (nixpkgs) failed evaluation (.*unexpected argument" "$root/update.log"; then
    cat "$root/update.log" >&2
    return 1
  fi

  (cd "$dir" && "$NFU_BIN" build) >"$root/build.log" 2>&1 || {
    cat "$root/build.log" >&2
    return 1
  }
  [ "$(cd "$dir" && "$NFU_BIN" status --json |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["lockPairStatus"])')" = "validated" ]

  echo "packages_that_do_not_evaluate_fall_back ok"
)

# Nix exits successfully without writing flake.lock when an input has
# uncommitted changes, which must not pass for unchanged inputs.
an_input_with_uncommitted_changes_fails_the_update() (
  # Lix writes the lock instead, with the changed content and its hash.
  if nix --version | grep -q Lix; then
    echo "an_input_with_uncommitted_changes_fails_the_update skipped on Lix"
    return 0
  fi
  local root="$TMP_ROOT/dirty-input" name
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local dir="$root/repo" log="$root/log"
  for name in a b; do
    init_git_repo "$root/$name"
    printf '{ outputs = _: { name = "%s"; }; }\n' "$name" > "$root/$name/flake.nix"
    git -C "$root/$name" add flake.nix
    git -C "$root/$name" commit -q -m "chore: $name"
  done
  init_git_repo "$dir"
  cat > "$dir/flake.nix" <<EOF
{
  inputs.a.url = "git+file://$root/a";
  inputs.b.url = "git+file://$root/b";

  outputs = { a, ... }: {
    nfu = import ./nfu.nix;
    packages."$SYSTEM".default = derivation {
      name = "nfu-dirty-input-\${a.name}"; system = "$SYSTEM";
      builder = "/bin/sh"; args = [ "-c" "echo ok > \$out" ];
    };
  };
}
EOF
  cat > "$dir/nfu.nix" <<EOF
{
  targets.default = {
    attr = "packages.$SYSTEM.default";
    checks = false;
    inputs.primary = "a";
    fallback.enable = false;
  };
}
EOF
  git -C "$dir" add flake.nix nfu.nix
  (cd "$dir" && nix flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: init"

  git -C "$root/a" commit -q --allow-empty -m "chore: a moves"
  echo "# uncommitted" >> "$root/b/flake.nix"
  # nfu's own worktree is then dirty as well.
  echo "# uncommitted" >> "$dir/flake.nix"
  local refused="Nix did not write flake.lock, because the input 'git+file://$root/b' is not locked"
  local rc before
  before="$(sha256sum "$dir/flake.lock")"
  rc=0
  (cd "$dir" && "$NFU_BIN" update) >"$log" 2>&1 || rc=$?
  if [ "$rc" -ne 1 ] || ! grep -qF "$refused" "$log" || grep -qF "is dirty" "$log"; then
    echo "update should have refused the dirty input, got exit $rc:" >&2
    cat "$log" >&2
    return 1
  fi
  [ "$before" = "$(sha256sum "$dir/flake.lock")" ]
  if grep -F "is dirty" "$dir/.git/nfu/last-failure.log" | grep -qvF "'$root/b'"; then
    echo "the failure log reports nfu's own worktree:" >&2
    cat "$dir/.git/nfu/last-failure.log" >&2
    return 1
  fi

  # The way out that the message names.
  (cd "$dir" && "$NFU_BIN" update --input a) >"$log" 2>&1 || { cat "$log" >&2; return 1; }
  if [ "$before" = "$(sha256sum "$dir/flake.lock")" ] || grep -qF "is dirty" "$log"; then
    echo "update --input a should have moved a:" >&2
    cat "$log" >&2
    return 1
  fi

  # Without a lock there is nothing to keep for b.
  git -C "$dir" rm -q -f flake.lock
  git -C "$dir" commit -q -m "chore: no lock"
  rc=0
  (cd "$dir" && "$NFU_BIN" update) >"$log" 2>&1 || rc=$?
  if [ "$rc" -ne 1 ] || ! grep -qF "$refused" "$log" || [ -e "$dir/flake.lock" ]; then
    echo "update without a lock should have refused the dirty input, got exit $rc:" >&2
    cat "$log" >&2
    return 1
  fi

  echo "an_input_with_uncommitted_changes_fails_the_update ok"
)

# The lines of a printed snippet from the line `$2` to the line `$3`, without
# the indentation of the snippet.
snippet_block() {
  python3 - "$@" <<'PY'
import sys
path, start, end = sys.argv[1:]
with open(path, encoding="utf-8") as fh:
    lines = fh.read().splitlines()
begin = next(i for i, line in enumerate(lines) if line == "   " + start)
stop = next(i for i in range(begin, len(lines)) if lines[i] == "   " + end)
print("\n".join(line[3:] for line in lines[begin : stop + 1]))
PY
}

# Pastes what `nfu init` prints into a flake of each kind and evaluates the
# result. Real NixOS; nix-darwin and Home Manager are stood in for by the
# module system, with the arguments that they take.
init_snippets_evaluate() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local root="$TMP_ROOT/snippets" kind
  for kind in nixos darwin home; do
    local dir="$root/$kind"
    init_git_repo "$dir"
    cat >"$dir/machine.nix" <<'EOF'
{
  boot.isContainer = true;
  nixpkgs.hostPlatform = "x86_64-linux";
  system.stateVersion = "25.05";
}
EOF
    # The parts of nix-darwin and Home Manager that the nfu modules use.
    cat >"$dir/stubs.nix" <<'EOF'
{ nixpkgs, system }:
let
  inherit (nixpkgs) lib;
  list = lib.mkOption {
    type = lib.types.listOf lib.types.unspecified;
    default = [ ];
  };
in
{
  darwinSystem =
    {
      specialArgs ? { },
      modules,
    }:
    let
      eval = lib.evalModules {
        inherit specialArgs;
        modules = [
          (
            { config, ... }:
            {
              options.environment.systemPackages = list;
              options.nixpkgs.overlays = list;
              options.assertions = list;
              config._module.args.pkgs = import nixpkgs {
                inherit system;
                inherit (config.nixpkgs) overlays;
              };
            }
          )
        ]
        ++ modules;
      };
      inherit (eval._module.args) pkgs;
    in
    eval
    // {
      inherit pkgs;
      system = pkgs.writeText "nfu-darwin" "ok";
    };
  homeManagerConfiguration =
    {
      pkgs,
      extraSpecialArgs ? { },
      modules,
    }:
    lib.evalModules {
      specialArgs = extraSpecialArgs;
      modules = [
        {
          options.home.packages = list;
          options.warnings = list;
          config._module.args.pkgs = pkgs;
        }
      ]
      ++ modules;
    }
    // {
      inherit pkgs;
      activationPackage = pkgs.writeText "nfu-home" "ok";
    };
}
EOF

    # $1: the input, $2: the arguments of outputs, $3: the special arguments,
    # $4: the module, $5: the targets, $6: the overlay of `pkgs`.
    write_flake() {
      local host
      case "$kind" in
        nixos) host="nixosConfigurations.host = nixpkgs.lib.nixosSystem {
        $3
        modules = [
          ./machine.nix
          $4
        ];
      };" ;;
        darwin) host="darwinConfigurations.host = (import ./stubs.nix { inherit nixpkgs; system = \"$SYSTEM\"; }).darwinSystem {
        $3
        modules = [
          $4
        ];
      };" ;;
        home) host="homeConfigurations.\"user@host\" = (import ./stubs.nix { inherit nixpkgs; system = \"$SYSTEM\"; }).homeManagerConfiguration {
        pkgs = import nixpkgs {
          system = \"$SYSTEM\";
          overlays = [
            $6
          ];
        };
        $3
        modules = [
          $4
        ];
      };" ;;
      esac
      cat >"$dir/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";
  $1

  outputs =
    $2
    {
      $host

      $5
    };
}
EOF
    }

    write_flake "" '{ self, nixpkgs, ... }@inputs:' "" "" "" ""
    git -C "$dir" add flake.nix machine.nix stubs.nix
    (cd "$dir" && nix flake lock) >/dev/null 2>&1

    local target=host call=nixosSystem special=specialArgs section=nixosConfigurations.host
    local -a args=()
    case "$kind" in
      darwin)
        call=darwinSystem section=darwinConfigurations.host
        args=(--mode explicit)
        ;;
      home)
        target=user@host call=homeManagerConfiguration special=extraSpecialArgs
        section='homeConfigurations."user@host"'
        args=(--mode explicit)
        ;;
    esac
    (cd "$dir" && "$NFU_BIN" init --target "$target" ${args[@]+"${args[@]}"}) >"$root/$kind.out"
    grep -qF "in the call of $call:" "$root/$kind.out"

    local input special_args module targets overlay=""
    input="$(snippet_block "$root/$kind.out" 'inputs.nfu = {' '};' |
      sed "s|\"github:rodrgz/nfu\"|\"path:$REPO_SOURCE\"|")"
    special_args="$(snippet_block "$root/$kind.out" "$special = { inherit inputs; };" "$special = { inherit inputs; };")"
    module="$(snippet_block "$root/$kind.out" '(' ')')"
    targets="$(snippet_block "$root/$kind.out" 'nfu.targets = nfu.lib.hosts self;' 'nfu.targets = nfu.lib.hosts self;')"
    if [ "$kind" = home ]; then
      overlay="$(snippet_block "$root/$kind.out" '(inputs.nfu.lib.mkOverlay {' '})')"
    fi
    write_flake "$input" '{ self, nixpkgs, nfu, ... }@inputs:' "$special_args" "$module" "$targets" "$overlay"

    git -C "$dir" add flake.nix nfu.lock
    (cd "$dir" && nix flake lock) >/dev/null 2>&1
    git -C "$dir" add flake.lock
    git -C "$dir" commit -q -m "chore: paste the snippet"

    local found
    found="$(cd "$dir" && nix eval --json '.#.nfu.targets')"
    python3 - "$found" "$target" "$section" <<'PY'
import json, sys
assert json.loads(sys.argv[1]) == {sys.argv[2]: {"attr": sys.argv[3]}}, sys.argv[1]
PY
    # The module takes the policy that was printed, and the overlay applies.
    found="$(cd "$dir" && nix eval --json ".#$section.config.programs.nfu._internal.spec.packages.mode")"
    case "$kind" in
      nixos) [ "$found" = '"auto"' ] ;;
      *) [ "$found" = '"explicit"' ] ;;
    esac
    (cd "$dir" && nix eval --raw ".#$section.pkgs.hello.name") >/dev/null
    (cd "$dir" && "$NFU_BIN" update --locked -v) >"$root/$kind.update" 2>&1 || {
      cat "$root/$kind.update" >&2
      return 1
    }
    grep -qF 'policy from programs.nfu' "$root/$kind.update"
  done

  # A flake output: the printed overlay and entry.
  local dir="$root/attr"
  init_git_repo "$dir"
  write_attr_flake() {
    cat >"$dir/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";
  $1

  outputs =
    $2
    let
      pkgs = import nixpkgs {
        system = "$SYSTEM";
        overlays = [
          $3
        ];
      };
    in
    {
      packages.$SYSTEM.default = pkgs.writeText "nfu-snippet" "ok";

      $4
    };
}
EOF
  }
  write_attr_flake "" '{ nixpkgs, ... }@inputs:' "" ""
  git -C "$dir" add flake.nix
  (cd "$dir" && "$NFU_BIN" init --attr "packages.$SYSTEM.default" --pkgs-attr "packages.$SYSTEM") >"$root/attr.out"
  local input overlay entry
  input="$(snippet_block "$root/attr.out" 'inputs.nfu = {' '};' |
    sed "s|\"github:rodrgz/nfu\"|\"path:$REPO_SOURCE\"|")"
  overlay="$(snippet_block "$root/attr.out" '(inputs.nfu.lib.mkOverlay {' '})')"
  entry="$(snippet_block "$root/attr.out" 'nfu.targets.default = {' '};')"
  write_attr_flake "$input" '{ nixpkgs, nfu, ... }@inputs:' "$overlay" "$entry"
  git -C "$dir" add flake.nix nfu.lock
  (cd "$dir" && nix flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: paste the entry"
  (cd "$dir" && "$NFU_BIN" update --locked && "$NFU_BIN" build) >"$root/attr.update" 2>&1 || {
    cat "$root/attr.update" >&2
    return 1
  }

  echo "init_snippets_evaluate ok"
)

# A flake for the cases below, with what the caller puts in its outputs.
write_output_flake() {
  local dir="$1" outputs="$2"
  cat >"$dir/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$NIXPKGS_PATH";

  outputs =
    { nixpkgs, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
    in
    {
      $outputs
    };
}
EOF
}

# `.#nfu` is a package named nfu when there is one; the output is `.#.nfu`.
the_output_is_read_past_a_package_named_nfu() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local dir="$TMP_ROOT/named-nfu"
  init_git_repo "$dir"
  write_output_flake "$dir" "packages.$SYSTEM.default = pkgs.writeText \"nfu-output\" \"ok\";
      packages.$SYSTEM.nfu = pkgs.writeText \"a-package-named-nfu\" \"ok\";
      nfu.targets.default.attr = \"packages.$SYSTEM.default\";"
  git -C "$dir" add flake.nix
  (cd "$dir" && "$NFU_BIN" init) >/dev/null 2>&1
  git -C "$dir" add nfu.lock
  git -C "$dir" commit -q -m "chore: a package named nfu"

  (cd "$dir" && "$NFU_BIN" update && "$NFU_BIN" build) >"$dir.log" 2>&1 || {
    cat "$dir.log" >&2
    return 1
  }
  [ "$(cd "$dir" && nix eval --raw '.#nfu.name')" = a-package-named-nfu ]

  echo "the_output_is_read_past_a_package_named_nfu ok"
)

a_broken_host_does_not_stop_the_others() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local dir="$TMP_ROOT/broken-host"
  init_git_repo "$dir"
  cat >"$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs.url = "path:$NIXPKGS_PATH";
    nfu = {
      url = "path:$REPO_SOURCE";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      nfu,
    }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
    in
    {
      nixosConfigurations.host = {
        inherit pkgs;
        config.system.build.toplevel = pkgs.writeText "nfu-good-host" "ok";
      };
      nixosConfigurations.broken = throw "this host is broken";
      nfu.targets = nfu.lib.hosts self;
    };
}
EOF
  printf '{"targets":{},"version":1}\n' >"$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.lock
  (cd "$dir" && nix flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: a good and a broken host"

  (cd "$dir" && "$NFU_BIN" update --target host && "$NFU_BIN" build --target host) >"$dir.log" 2>&1 || {
    cat "$dir.log" >&2
    return 1
  }
  git -C "$dir" add flake.lock nfu.lock
  local command
  for command in "update" "update --target broken" "build --target broken"; do
    # shellcheck disable=SC2086
    if (cd "$dir" && "$NFU_BIN" $command) >"$dir.log" 2>&1; then
      echo "$command should have failed on the broken host" >&2
      return 1
    fi
    grep -qF "this host is broken" "$dir.log" || { cat "$dir.log" >&2; return 1; }
    git -C "$dir" diff --quiet
  done

  echo "a_broken_host_does_not_stop_the_others ok"
)

# Every way in which the output can't be read keeps both locks, and `status`
# still reports them.
an_unreadable_output_keeps_the_locks() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local dir="$TMP_ROOT/unreadable-output" log="$TMP_ROOT/unreadable-output.log"
  local packages="packages.$SYSTEM.default = pkgs.writeText \"nfu-output\" \"ok\";"
  local output="nfu.targets.default.attr = \"packages.$SYSTEM.default\";"
  init_git_repo "$dir"
  write_output_flake "$dir" "$packages
      $output"
  printf '{"targets":{},"version":1}\n' >"$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.lock
  (cd "$dir" && nix flake lock) >/dev/null 2>&1
  git -C "$dir" add flake.lock
  git -C "$dir" commit -q -m "chore: readable output"
  (cd "$dir" && "$NFU_BIN" build) >"$log" 2>&1 || { cat "$log" >&2; return 1; }
  printf '{"targets":{"default":{"overrides":{"hello":{"detail":"","input":"nixpkgs","reason":"cache-miss","source":"input"}},"primary":"nixpkgs"}},"version":1}\n' >"$dir/nfu.lock"
  cp "$dir/flake.lock" "$log.flake.lock"
  cp "$dir/nfu.lock" "$log.nfu.lock"

  # The output, and the whole function of the outputs, whose failure Nix
  # reports as a missing attribute.
  local broken message command expected
  for broken in output function; do
    if [ "$broken" = output ]; then
      write_output_flake "$dir" "$packages
      nfu = throw \"the output is broken\";"
      message="the output is broken"
    else
      write_output_flake "$dir" "$packages
      $output"
      sed -i 's/^    let$/    builtins.seq (1 + "a") (\n    let/; s/^    };$/    });/' "$dir/flake.nix"
      message="to an integer"
    fi
    for command in "update" "update --locked" "update --dry-run" "build"; do
      # shellcheck disable=SC2086
      if (cd "$dir" && "$NFU_BIN" $command) >"$log" 2>&1; then
        echo "$command should have failed with a broken $broken" >&2
        return 1
      fi
      if ! grep -qF "$message" "$log" || grep -qF 'has no `nfu` output' "$log"; then
        cat "$log" >&2
        return 1
      fi
      cmp "$dir/flake.lock" "$log.flake.lock"
      cmp "$dir/nfu.lock" "$log.nfu.lock"
    done
    (cd "$dir" && "$NFU_BIN" status) >"$log" 2>&1 || { cat "$log" >&2; return 1; }
    for expected in "Lock pair: unknown" "The configuration could not be read:" "$message" "hello" "Last successful build: 2"; do
      grep -qF "$expected" "$log" || { echo "missing $expected" >&2; cat "$log" >&2; return 1; }
    done
  done

  write_output_flake "$dir" "$packages"
  for command in "update --locked" "status"; do
    # shellcheck disable=SC2086
    if (cd "$dir" && "$NFU_BIN" $command) >"$log" 2>&1; then
      echo "$command should have failed without an output" >&2
      return 1
    fi
    grep -qF 'nfu.targets = nfu.lib.hosts self;' "$log" || { cat "$log" >&2; return 1; }
    cmp "$dir/nfu.lock" "$log.nfu.lock"
  done

  write_output_flake "$dir" "$packages
      $output"
  rm "$dir/flake.lock"
  (cd "$dir" && "$NFU_BIN" status) >"$log" 2>&1 || { cat "$log" >&2; return 1; }
  grep -qF "Lock pair: missing" "$log" || { cat "$log" >&2; return 1; }
  grep -qF "The configuration could not be read:" "$log" || { cat "$log" >&2; return 1; }
  test ! -e "$dir/flake.lock"

  echo "an_unreadable_output_keeps_the_locks ok"
)

a_preview_is_reused_without_a_flake_lock() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local dir="$TMP_ROOT/preview-no-lock"
  init_git_repo "$dir"
  write_output_flake "$dir" "packages.$SYSTEM.default = pkgs.writeText \"nfu-output\" \"ok\";
      nfu.targets.default.attr = \"packages.$SYSTEM.default\";"
  printf '{"targets":{},"version":1}\n' >"$dir/nfu.lock"
  git -C "$dir" add flake.nix nfu.lock
  git -C "$dir" commit -q -m "chore: no flake.lock"

  (cd "$dir" && "$NFU_BIN" update --dry-run) >/dev/null
  test ! -e "$dir/flake.lock"
  local report
  report="$(cd "$dir" && "$NFU_BIN" update --json)"
  python3 - "$report" <<'PY'
import json, sys
assert json.loads(sys.argv[1])["previewReused"] is True, sys.argv[1]
PY
  test -f "$dir/flake.lock"

  echo "a_preview_is_reused_without_a_flake_lock ok"
)

# An edit during update stops it only when it changes the policy of a target. A
# nix in front of the real one makes the edit when nfu first reads the output,
# which is after nfu copied the tracked files.
a_concurrent_edit_aborts_only_when_it_changes_the_policy() (
  export NIX_CONFIG=$'substituters =\nextra-substituters =\nfallback = false\nexperimental-features = nix-command flakes'
  local root="$TMP_ROOT/concurrent-edit"
  local dir="$root/repo" log="$root/update.log"
  mkdir -p "$root/bin" "$root/extra" "$root/other-extra"
  echo '{ outputs = _: { }; }' >"$root/extra/flake.nix"
  echo '{ outputs = _: { }; }' >"$root/other-extra/flake.nix"
  init_git_repo "$dir"
  cat >"$dir/flake.nix" <<EOF
{
  inputs = {
    nixpkgs.url = "path:$NIXPKGS_PATH";
    extra.url = "path:$root/extra";
    nfu = {
      url = "path:$REPO_SOURCE";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, nfu, ... }:
    let
      pkgs = import nixpkgs { system = "$SYSTEM"; };
      # The parts of NixOS that the nfu module and the CLI use.
      base = { lib, ... }: {
        options = {
          environment.systemPackages = lib.mkOption { type = lib.types.listOf lib.types.package; };
          nixpkgs.overlays = lib.mkOption { type = lib.types.listOf lib.types.unspecified; };
          assertions = lib.mkOption { type = lib.types.listOf lib.types.attrs; };
          system.build.toplevel = lib.mkOption { type = lib.types.package; };
        };
        config._module.args.pkgs = pkgs;
        config.system.build.toplevel = pkgs.writeText "nfu-concurrent-host" "host";
      };
    in {
      nfu.targets.host.attr = "nixosConfigurations.host";
      nixosConfigurations.host = nixpkgs.lib.evalModules {
        modules = [ base nfu.nixosModules.default ./host.nix ];
      } // { inherit pkgs; };
    };
}
EOF
  echo '{ programs.nfu.enable = true; }' >"$dir/host.nix"
  echo 'first' >"$dir/notes"
  printf '{"targets":{},"version":1}\n' >"$dir/nfu.lock"
  git -C "$dir" add flake.nix host.nix notes nfu.lock
  git -C "$dir" commit -q -m "chore: no flake.lock yet"

  cat >"$root/bin/nix" <<EOF
#!/usr/bin/env bash
if [[ "\$*" == *" .#.nfu" ]] && [ -d "$root/edit" ]; then
  cp -R "$root/edit/." "$dir/"
  rm -r "$root/edit"
fi
exec "$(command -v nix)" "\$@"
EOF
  chmod +x "$root/bin/nix"
  # Runs update while the files in $root/edit replace those of the checkout.
  update_with_edit() {
    local status=0
    (cd "$dir" && PATH="$root/bin:$PATH" "$NFU_BIN" update -v) >"$log" 2>&1 || status=$?
    if [ -e "$root/edit" ]; then
      echo "the edit was not made" >&2
      status=99
    fi
    git -C "$dir" checkout -q -- flake.nix host.nix notes
    return "$status"
  }
  # Expects update to fail with every given text, and to write nothing.
  rejected() {
    if update_with_edit; then
      echo "update published across a concurrent edit" >&2
      cat "$log" >&2
      return 1
    fi
    local expected
    for expected in "$@"; do
      grep -qF "$expected" "$log" || { echo "missing $expected" >&2; cat "$log" >&2; return 1; }
    done
    test ! -e "$dir/flake.lock"
    git -C "$dir" diff --quiet -- nfu.lock
  }

  mkdir "$root/edit"
  echo '{ programs.nfu = { enable = true; fallback.enable = false; }; }' >"$root/edit/host.nix"
  rejected "the configuration or policy of target 'host' changed concurrently" || return 1

  mkdir "$root/edit"
  sed 's|/extra"|/other-extra"|' "$dir/flake.nix" >"$root/edit/flake.nix"
  rejected "nfu could not check whether the policy changed" "lock file" || return 1

  mkdir "$root/edit"
  sed '1i # A comment.' "$dir/flake.nix" >"$root/edit/flake.nix"
  echo 'second' >"$root/edit/notes"
  echo '{ programs.nfu.enable = true; } # the same policy' >"$root/edit/host.nix"
  update_with_edit || { cat "$log" >&2; return 1; }
  grep -qF "left the configuration and policy of the updated targets unchanged" "$log" ||
    { cat "$log" >&2; return 1; }
  test -f "$dir/flake.lock"

  echo "a_concurrent_edit_aborts_only_when_it_changes_the_policy ok"
)

run_case() {
  local name="$1"
  case "$name" in
    update_allows_ifd_by_default)
      update_allows_ifd_by_default
      ;;
    init_snippets_evaluate)
      init_snippets_evaluate
      ;;
    the_output_is_read_past_a_package_named_nfu)
      the_output_is_read_past_a_package_named_nfu
      ;;
    a_broken_host_does_not_stop_the_others)
      a_broken_host_does_not_stop_the_others
      ;;
    an_unreadable_output_keeps_the_locks)
      an_unreadable_output_keeps_the_locks
      ;;
    a_preview_is_reused_without_a_flake_lock)
      a_preview_is_reused_without_a_flake_lock
      ;;
    a_concurrent_edit_aborts_only_when_it_changes_the_policy)
      a_concurrent_edit_aborts_only_when_it_changes_the_policy
      ;;
    packages_that_do_not_evaluate_fall_back)
      packages_that_do_not_evaluate_fall_back
      ;;
    an_input_with_uncommitted_changes_fails_the_update)
      an_input_with_uncommitted_changes_fails_the_update
      ;;
    two_targets_share_pins_and_keep_their_own_validation)
      two_targets_share_pins_and_keep_their_own_validation
      ;;
    a_lock_from_another_version_is_replaced_by_the_printed_command)
      a_lock_from_another_version_is_replaced_by_the_printed_command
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
    one_policy_source_per_target)
      one_policy_source_per_target
      ;;
    nfu_lib_hosts_attrs_resolve)
      nfu_lib_hosts_attrs_resolve
      ;;
    workflow_reference_documents_commands)
      workflow_reference_documents_commands
      ;;
    worktree_matches_nix_with_bracket_filenames)
      worktree_matches_nix_with_bracket_filenames
      ;;
    build_verifies_input_override_provenance)
      build_verifies_input_override_provenance
      ;;
    auto_discovery_preserves_broken_primary_package_override)
      auto_discovery_preserves_broken_primary_package_override secondary
      ;;
    auto_discovery_requires_package_coverage)
      auto_discovery_requires_package_coverage
      ;;
    retried_downloads_pass_and_failed_caches_abort)
      retried_downloads_pass_and_failed_caches_abort
      ;;
    update_refuses_overrides_that_rebuild_dependents)
      update_refuses_overrides_that_rebuild_dependents
      ;;
    path_last_known_good)
      auto_discovery_preserves_broken_primary_package_override last_known_good
      ;;
    submodules_last_known_good)
      auto_discovery_preserves_broken_primary_package_override last_known_good submodules
      ;;
    release_cache_requires_local_substitution_and_remote_closure)
      release_cache_requires_local_substitution_and_remote_closure
      ;;
    *)
      echo "unknown test case: $name" >&2
      return 2
      ;;
  esac
}

for case_name in "$@"; do
  run_case "$case_name"
done
