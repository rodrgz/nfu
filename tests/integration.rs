//! Integration tests for the `nfu` CLI.

use std::fs::{self, File};
use std::io::Read as _;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestHarness {
    root: PathBuf,
    repo_dir: PathBuf,
    bin_dir: PathBuf,
    state_dir: PathBuf,
}

impl TestHarness {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "nfu-inttest-{}-{}-{}",
            name,
            std::process::id(),
            id
        ));
        if root.exists() {
            let _ = fs::remove_dir_all(&root);
        }
        let repo_dir = root.join("repo");
        let bin_dir = root.join("fake-bin");
        let state_dir = root.join("fake-state");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        let harness = Self {
            root,
            repo_dir,
            bin_dir,
            state_dir,
        };
        harness.install_fake_nix();
        harness.init_git_repo();
        harness
    }

    fn init_git_repo(&self) {
        self.git(&["init", "-b", "main"]);
        self.git(&["config", "user.name", "Test User"]);
        self.git(&["config", "user.email", "test@example.com"]);
        fs::write(self.repo_dir.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        fs::write(
            self.repo_dir.join("flake.lock"),
            make_flake_lock("rev-init", "sha256-init=", "other-init"),
        )
        .unwrap();
        fs::write(
            self.repo_dir.join("nfu.lock"),
            "{\n  \"overrides\": {},\n  \"version\": 1\n}\n",
        )
        .unwrap();
        fs::write(
            self.repo_dir.join("nfu.toml"),
            r#"version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
checks = true

[fallback]
enable = true

[packages]
mode = "explicit"
include = ["qutebrowser"]
"#,
        )
        .unwrap();
        self.git(&["add", "flake.nix", "flake.lock", "nfu.lock", "nfu.toml"]);
        self.git(&["commit", "-m", "chore: initial fixture"]);
    }

    fn install_fake_nix(&self) {
        // Pure POSIX shell + standard utilities fake `nix` controlled by files in `state_dir`.
        let script = format!(
            r#"#!/bin/sh
set -eu
STATE_DIR="{state_dir}"

# Read current repo's nixpkgs rev and qutebrowser override from $PWD
cur_rev() {{
  grep -A6 '"nixpkgs_3"' flake.lock 2>/dev/null | sed -n 's/.*"rev": "\([^"]*\)".*/\1/p' | head -n 1 || true
}}

qb_override_source() {{
  lock_file="nfu.lock"
  if [ -f nfu.toml ]; then
    cfg_lock=$(sed -n 's/^lock_file = "\([^"]*\)"/\1/p' nfu.toml | head -n 1)
    if [ -n "$cfg_lock" ]; then lock_file="$cfg_lock"; fi
  fi
  if [ ! -f "$lock_file" ]; then echo "primary"; return; fi
  if grep -q '"source": "input"' "$lock_file"; then
    echo "stable"
  elif [ "$lock_file" != "primary" ] && grep -q '"source": "release"' "$lock_file"; then
    sed -n 's/.*"rev": "\([^"]*\)".*/\1/p' "$lock_file" | head -n 1
  elif grep -q '"source": "last-known-good"' "$lock_file"; then
    rev=$(sed -n 's/.*"rev": "\([^"]*\)".*/\1/p' "$lock_file" | head -n 1)
    echo "lkg:$rev"
  else
    echo "primary"
  fi
}}

read_flag() {{
  if [ -f "$STATE_DIR/$1" ]; then cat "$STATE_DIR/$1"; else echo "${{2:-}}"; fi
}}

sub="${{1:-}}"
shift || true

case "$sub" in
  flake)
    sub2="${{1:-}}"
    shift || true
    case "$sub2" in
      show)
        if [ -f "$STATE_DIR/show-error" ]; then exit 1; fi
        if [ -f "$STATE_DIR/show-opaque-home" ]; then
          printf '{{"nixosConfigurations":{{"lambda":{{"type":"nixos-configuration"}}}},"homeConfigurations":{{"type":"unknown"}}}}\n'
          exit 0
        fi
        printf '{{"nixosConfigurations":{{"lambda":{{}}}},"homeConfigurations":{{"home":{{}}}}}}\n'
        exit 0
        ;;
      update)
        if [ -f "$STATE_DIR/check-update-inputs" ] && [ "$#" -gt 0 ]; then
          if [ "$1" != "--" ]; then
            echo "fake nix: expected -- separator before inputs" >&2
            exit 99
          fi
          shift
          for inp in "$@"; do
            if [ "$inp" = "nonexistent-foo" ]; then
              echo "warning: 'nonexistent-foo' does not match any input of this flake" >&2
              exit 0
            fi
          done
        fi
        if [ -f "$STATE_DIR/inspect-overlay" ]; then
          name=' configuração
.nix '
          [ ! -L "$name" ] && [ "$(cat "$name")" = after ] || exit 41
          [ ! -e deleted ] && [ ! -L deleted ] || exit 42
          [ -L changed ] && [ "$(readlink changed)" = missing ] || exit 43
        fi
        if [ -f "$STATE_DIR/inspect-staged" ]; then
          git ls-files --error-unmatch -- staged-module.nix >/dev/null 2>&1 || exit 44
          [ "$(cat staged-module.nix)" = "staged-content" ] || exit 45
        fi
        if [ "$(read_flag block-update)" = "1" ]; then
          printf '%s\n' "$PWD" > "$STATE_DIR/active-worktree"
          exec sleep 60
        fi
        if [ -f "$STATE_DIR/partial-update" ] && [ "$#" -gt 0 ]; then
          shift # --
          for inp in "$@"; do
            if [ "$inp" = "nixpkgs" ]; then
              sed -i 's/"rev": "rev-init"/"rev": "rev-1"/g; s/"narHash": "sha256-init="/"narHash": "sha256-1="/g' flake.lock
            elif [ "$inp" = "other" ]; then
              sed -i 's/"rev": "other-init"/"rev": "other-2"/g; s/"narHash": "sha256-other-init="/"narHash": "sha256-other-2="/g' flake.lock
            fi
          done
          exit 0
        fi
        next_lock="$STATE_DIR/next-flake.lock"
        if [ -f "$next_lock" ]; then
          cp "$next_lock" flake.lock
        fi
        exit 0
        ;;
      check)
        rev="$(cur_rev)"
        src="$(qb_override_source)"
        if [ "$(read_flag fail-check-rev)" = "$rev" ] && [ "$src" = "primary" ]; then
          echo "error: flake check failed on $rev" >&2
          exit 1
        fi
        exit 0
        ;;
      metadata)
        if echo "$*" | grep -q 'github:'; then
          rev=$(echo "$*" | sed 's|.*/||')
          printf '{{"locked":{{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"%s","narHash":"sha256-pin="}}}}\n' "$rev"
          exit 0
        fi
        printf '{{"path":"."}}\n'
        exit 0
        ;;
    esac
    ;;
  eval)
    all_args="$*"
    if echo "$all_args" | grep -q ".#homeConfigurations" && echo "$all_args" | grep -q "builtins.attrNames"; then
      printf '["erik@generic","erik@lambda"]\n'
      exit 0
    fi
    if echo "$all_args" | grep -q 'passthru.nfuRevision'; then
      if [ -f "$STATE_DIR/ignore-overlay" ]; then echo ignored; exit 0; fi
      pinned="$(qb_override_source)"
      echo "${{pinned#lkg:}}"
      exit 0
    fi
    if echo "$all_args" | grep -q 'editor\.version'; then
      if [ -f "$STATE_DIR/fail-editor-version" ]; then
        echo "error: attribute 'version' missing" >&2
        exit 1
      fi
      echo 2.0.0
      exit 0
    fi
    if echo "$all_args" | grep -q 'qutebrowser\.version'; then
      echo 3.6.0
      exit 0
    fi
    if echo "$all_args" | grep -q ".outPath"; then
      rev="$(cur_rev)"
      src="$(qb_override_source)"
      printf '/nix/store/out-%s-%s-qutebrowser\n' "$rev" "$src"
      exit 0
    fi
    if echo "$all_args" | grep -q -- "--apply builtins\.isAttrs$"; then
      if [ "$(read_flag fail-local-module)" = "1" ]; then
        echo "error: syntax error, unexpected '}}', at hosts/lambda/default.nix:12:1" >&2
        exit 1
      fi
      if echo "$all_args" | grep -q "absentRoot"; then
        echo "error: flake does not provide attribute 'absentRoot'" >&2
        exit 1
      fi
      if echo "$all_args" | grep -q "scalarRoot"; then
        printf 'false\n'
        exit 0
      fi
      printf 'true\n'
      exit 0
    fi
    if ! echo "$all_args" | grep -q -- "--apply" && echo "$all_args" | grep -q "hello\.drvPath"; then
      echo "error: unexpected hello.drvPath preflight" >&2
      exit 1
    fi
    if ! echo "$all_args" | grep -q -- "--apply" && echo "$all_args" | grep -q "\.drvPath"; then
      src="$(qb_override_source)"
      if echo "$all_args" | grep -q "editor\.drvPath" && [ "$src" = "stable" ] && [ -f "$STATE_DIR/fail-secondary-editor-drv" ]; then
        echo "error: attribute 'editor' missing from stable" >&2
        exit 1
      fi
      printf '/nix/store/11111111111111111111111111111111-pkg.drv\n'
      exit 0
    fi
    if echo "$all_args" | grep -q "_internal.spec"; then
      echo "error: flake does not provide attribute 'config.programs.nfu._internal.spec'" >&2
      exit 1
    fi
    if echo "$all_args" | grep -q "\.#tools"; then
      if [ -f "$STATE_DIR/missing-editor-in-tools" ]; then
        printf '[{{"attr":"editor","checkAttr":"editor","allowLocalBuild":false,"evalOk":false,"drvPath":"","version":""}}]\n'
      else
        printf '[{{"attr":"editor","checkAttr":"editor","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/66666666666666666666666666666666-editor.drv","version":"1.0.0"}}]\n'
      fi
      exit 0
    fi
    if echo "$all_args" | grep -q "nixosConfigurations.lambda.pkgs"; then
      rev="$(cur_rev)"
      allow_local="false"
      if echo "$all_args" | grep -q '"qutebrowser" = {{ allowLocalBuild = true;'; then
        allow_local="true"
      fi
      if echo "$all_args" | grep -q '"editor"'; then
        printf '[{{"attr":"editor","checkAttr":"check","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/55555555555555555555555555555555-check-%s.drv","version":"1.0.0"}}]\n' "$rev"
      elif echo "$all_args" | grep -q '"hello"'; then
        printf '[{{"attr":"hello","checkAttr":"hello","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/00000000000000000000000000000000-hello-%s.drv","version":"2.12.1"}},{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":%s,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}]\n' "$rev" "$allow_local" "$rev"
      else
        printf '[{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":%s,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}]\n' "$allow_local" "$rev"
      fi
      exit 0
    fi
    if echo "$all_args" | grep -q "nixosConfigurations.lambda" && echo "$all_args" | grep -q "mkTagOverlay"; then
      rev="$(cur_rev)"
      if [ -f packages.txt ] && grep -q "fclones" packages.txt; then
        printf '[{{"attr":"fclones","checkAttr":"fclones","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/44444444444444444444444444444444-fclones-%s.drv","version":"0.35.0"}},{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}]\n' "$rev" "$rev"
      else
        printf '[{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}]\n' "$rev"
      fi
      exit 0
    fi
    ;;
  config)
    sub2="${{1:-}}"
    key="${{2:-}}"
    if [ "$sub2" = "show" ] && [ "$key" = "substituters" ]; then
      printf 'https://cache.nixos.org https://custom.cachix.org\n'
      exit 0
    fi
    exit 0
    ;;
  path-info)
    all_args="$*"
    if [ -f "$STATE_DIR/archive" ]; then
      echo "$*" >> "$STATE_DIR/queries"
      if [ -f "$STATE_DIR/inconclusive" ]; then echo "error: failed to connect" >&2; exit 1; fi
      if echo "$*" | grep -q 'bbbbbbbbbbbb'; then
        echo "error: path '/nix/store/python3.14-pykeepass-4.2.0' is not valid" >&2
        exit 1
      fi
    fi
    if echo "$all_args" | grep -q -- "--recursive"; then
      # Simulate split closure: neither cache alone has the full recursive closure for rev-SPLIT:primary.
      if echo "$all_args" | grep -q "out-rev-SPLIT-primary-qutebrowser"; then
        exit 1
      fi
      if echo "$all_args" | grep -q "out-rev-MISS-primary-qutebrowser"; then
        exit 1
      fi
      exit 0
    fi
    if echo "$all_args" | grep -q -- "--json"; then
      if echo "$all_args" | grep -q "https://custom.cachix.org"; then
        if echo "$all_args" | grep -q "out-rev-SPLIT-primary-qutebrowser"; then
          printf '{{"/nix/store/out-rev-SPLIT-primary-qutebrowser":{{"references":["/nix/store/base-glibc"]}}}}\n'
          exit 0
        fi
        if echo "$all_args" | grep -q "out-rev-MISS-primary-qutebrowser"; then
          printf '{{"/nix/store/out-rev-MISS-primary-qutebrowser":{{"references":["/nix/store/missing-dep"]}}}}\n'
          exit 0
        fi
        printf '{{}}\n'
        exit 0
      fi
      if echo "$all_args" | grep -q "https://cache.nixos.org"; then
        if echo "$all_args" | grep -q "/nix/store/base-glibc"; then
          printf '{{"/nix/store/base-glibc":{{"references":[]}}}}\n'
          exit 0
        fi
        printf '{{}}\n'
        exit 0
      fi
    fi
    exit 1
    ;;
  build)
    all_args="$*"
    rev="$(cur_rev)"
    src="$(qb_override_source)"
    if echo "$all_args" | grep -q -- "--dry-run"; then
      if [ "$(read_flag network-error)" = "1" ]; then
        echo "warning: unable to download 'https://cache.nixos.org/abc.narinfo': Couldn't resolve host name (6)" >&2
        echo "these 1 derivations will be built:" >&2
        echo "  /nix/store/11111111111111111111111111111111-qutebrowser-$rev.drv" >&2
        exit 0
      fi
      # Check scenario table by rev + src when qutebrowser, fclones, or check is requested
      if echo "$all_args" | grep -q "fclones"; then
        rule_key="$rev:fclones:$src"
        rule="$(read_flag "rule-$rule_key" "ok")"
      elif echo "$all_args" | grep -q "\.check"; then
        rule="$(read_flag "rule-check-$src" "ok")"
      elif echo "$all_args" | grep -q "qutebrowser"; then
        rule_key="$rev:$src"
        rule="$(read_flag "rule-$rule_key" "ok")"
      else
        rule="ok"
      fi
      if [ "$rule" = "cache-miss" ]; then
        if echo "$all_args" | grep -q "fclones"; then
          echo "these 1 derivations will be built:" >&2
          echo "  /nix/store/44444444444444444444444444444444-fclones-$rev.drv" >&2
        else
          echo "these 2 derivations will be built:" >&2
          echo "  /nix/store/22222222222222222222222222222222-python3.13-pykeepass-4.2.0.drv" >&2
          echo "  /nix/store/11111111111111111111111111111111-qutebrowser-$rev.drv" >&2
        fi
        exit 0
      elif [ "$rule" = "eval-fail" ]; then
        echo "error: package qutebrowser is marked as broken" >&2
        exit 1
      else
        echo "these 1 paths will be fetched (2.0 MiB download, 8.0 MiB unpacked):" >&2
        echo "  /nix/store/33333333333333333333333333333333-qutebrowser" >&2
        exit 0
      fi
    else
      if [ -f "$STATE_DIR/otp-test" ]; then
        echo "error: Cannot build '/nix/store/abc-python3.14-pykeepass-4.2.0.drv'." >&2
        echo "       > FAILED tests/test_otp.py::test_decode_secret" >&2
        echo "       > E ValueError: OTP secret must be at least 80 bits after decoding" >&2
        echo "error: Cannot build '/nix/store/def-qutebrowser-3.7.0.drv'." >&2
        echo "error: Cannot build '/nix/store/xyz-nixos-system-lambda.drv'." >&2
        exit 1
      fi
      if [ -f "$STATE_DIR/require-local-nix" ]; then
        if [ ! -f local.nix ] || ! git ls-files --error-unmatch -- local.nix >/dev/null 2>&1; then
          echo "error: local.nix missing from flake" >&2
          exit 1
        fi
      fi
      if [ -f "$STATE_DIR/inspect-index-states" ]; then
        git ls-files --error-unmatch -- added.nix >/dev/null 2>&1 || exit 51
        [ "$(cat added.nix)" = "edited-am" ] || exit 52
        [ ! -e deleted-staged.nix ] && ! git ls-files --error-unmatch -- deleted-staged.nix >/dev/null 2>&1 || exit 53
        [ ! -e old.nix ] && ! git ls-files --error-unmatch -- old.nix >/dev/null 2>&1 || exit 54
        git ls-files --error-unmatch -- new.nix >/dev/null 2>&1 || exit 55
        [ "$(cat new.nix)" = "moved" ] || exit 56
      fi
      if [ -f "$STATE_DIR/inspect-untracked-lock" ]; then
        git ls-files --error-unmatch -- nfu.lock >/dev/null 2>&1 || exit 61
        [ ! -e local.nix ] && ! git ls-files --error-unmatch -- local.nix >/dev/null 2>&1 || exit 62
        [ "$(cat default.nix)" = "unstaged-edit" ] || exit 63
        [ -L link.nix ] && [ "$(readlink link.nix)" = "target-b" ] || exit 64
      fi
      # Actual full or package build
      rule_key="$rev:$src"
      rule="$(read_flag "build-$rule_key" "ok")"
      if [ "$rule" = "network" ]; then
        echo "checking substituter for $rule_key"
        echo "error: unable to download narinfo: Couldn't resolve host name (6)" >&2
        echo "build ended without a cache result" >&2
        exit 1
      elif [ "$rule" = "fail" ]; then
        echo "error: build failed for $rule_key" >&2
        exit 1
      fi
      exit 0
    fi
    ;;
esac

echo "fake nix: unhandled args: $sub $*" >&2
exit 1
"#,
            state_dir = self.state_dir.display()
        );
        let nix_path = self.bin_dir.join("nix");
        fs::write(&nix_path, script).unwrap();
        let mut perms = fs::metadata(&nix_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&nix_path, perms).unwrap();
    }

    fn set_state(&self, name: &str, value: &str) {
        fs::write(self.state_dir.join(name), value).unwrap();
    }

    fn clear_state(&self, name: &str) {
        let _ = fs::remove_file(self.state_dir.join(name));
    }

    fn set_next_flake_lock(&self, rev: &str, nar_hash: &str, other_rev: &str) {
        self.set_state(
            "next-flake.lock",
            &make_flake_lock(rev, nar_hash, other_rev),
        );
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.repo_dir)
            .args(args)
            .output()
            .expect("git exec");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn nfu_command(&self, args: &[&str]) -> Command {
        let bin = env!("CARGO_BIN_EXE_nfu");
        let old_path = std::env::var("PATH").unwrap_or_default();
        let new_path = format!("{}:{}", self.bin_dir.display(), old_path);
        let mut command = Command::new(bin);
        command
            .current_dir(&self.repo_dir)
            .env("PATH", new_path)
            .args(args);
        command
    }

    fn run_nfu(&self, args: &[&str]) -> Output {
        self.nfu_command(args).output().expect("run nfu")
    }

    fn read_nfu_lock(&self) -> String {
        fs::read_to_string(self.repo_dir.join("nfu.lock")).unwrap()
    }

    fn read_flake_lock(&self) -> String {
        fs::read_to_string(self.repo_dir.join("flake.lock")).unwrap()
    }

    fn has_any_nfu_ref(&self) -> bool {
        !self.git(&["for-each-ref", "refs/nfu"]).trim().is_empty()
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn make_flake_lock(nixpkgs_rev: &str, nar_hash: &str, other_rev: &str) -> String {
    format!(
        r#"{{
  "nodes": {{
    "child_other": {{
      "locked": {{
        "narHash": "sha256-child-{other_rev}=",
        "owner": "example",
        "repo": "child",
        "rev": "child-{other_rev}",
        "type": "github"
      }}
    }},
    "nixpkgs-stable": {{
      "locked": {{
        "narHash": "sha256-stable-hash=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "stable-rev-2611",
        "type": "github"
      }}
    }},
    "nixpkgs_3": {{
      "locked": {{
        "narHash": "{nar_hash}",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "{nixpkgs_rev}",
        "type": "github"
      }}
    }},
    "other": {{
      "inputs": {{
        "child": "child_other"
      }},
      "locked": {{
        "narHash": "sha256-{other_rev}=",
        "owner": "example",
        "repo": "other",
        "rev": "{other_rev}",
        "type": "github"
      }}
    }},
    "root": {{
      "inputs": {{
        "nixpkgs": "nixpkgs_3",
        "nixpkgs-stable": "nixpkgs-stable",
        "other": "other"
      }}
    }}
  }},
  "root": "root",
  "version": 7
}}
"#
    )
}

#[test]
fn lifecycle_a_b_c_d_e_and_result_preservation() {
    let h = TestHarness::new("lifecycle");
    let initial_head = h.git(&["rev-parse", "HEAD"]).trim().to_string();
    // Create a result symlink in repo root to verify --no-link preserves it.
    let result_link = h.repo_dir.join("result");
    symlink("/nix/store/original-result-target", &result_link).unwrap();

    // Attempt A: primary passes -> Lock A written in working tree (no commit, no Git ref), history recorded.
    h.set_next_flake_lock("rev-A", "sha256-hash-A=", "other-A");
    let out_a = h.run_nfu(&["update"]);
    assert!(
        out_a.status.success(),
        "Attempt A failed: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-A\""));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), initial_head);
    assert!(!h.has_any_nfu_ref());
    assert!(h.repo_dir.join(".git/nfu/history.jsonl").exists());

    // Attempt B: primary and last-known-good cache-miss, stable passes -> Lock B + stable override.
    h.set_next_flake_lock("rev-B", "sha256-hash-B=", "other-B");
    h.set_state("rule-rev-B:primary", "cache-miss");
    h.set_state("rule-rev-B:lkg:rev-A", "cache-miss");
    let out_b = h.run_nfu(&["update"]);
    assert!(
        out_b.status.success(),
        "Attempt B failed: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-B\""));
    assert!(h.read_nfu_lock().contains("\"input\": \"nixpkgs-stable\""));
    let status_b = h.run_nfu(&["status"]);
    let status_b_out = String::from_utf8_lossy(&status_b.stdout);
    assert!(status_b_out.contains("qutebrowser"));
    assert!(status_b_out.contains("stable"));
    assert!(status_b_out.contains("1 active override"));
    assert!(!status_b_out.contains("none recorded"));

    // Attempt C: primary cache-miss, both fallbacks available, last-known-good rev-A (NOT rev-B!) passes.
    h.set_next_flake_lock("rev-C", "sha256-hash-C=", "other-C");
    h.set_state("rule-rev-C:primary", "cache-miss");
    let out_c = h.run_nfu(&["update"]);
    assert!(
        out_c.status.success(),
        "Attempt C failed: {}",
        String::from_utf8_lossy(&out_c.stderr)
    );
    let stdout_c = String::from_utf8_lossy(&out_c.stdout);
    assert!(stdout_c.contains("[switched] qutebrowser"));
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-C\""));
    let lock_c = h.read_nfu_lock();
    assert!(lock_c.contains("\"source\": \"last-known-good\""));
    assert!(lock_c.contains("\"rev\": \"rev-A\""));
    assert!(lock_c.contains("\"narHash\": \"sha256-hash-A=\""));
    assert!(!lock_c.contains("approvedCommit"));

    // Attempt D: all 3 origins fail -> error, diagnostic preserved, locks remain at C!
    h.set_next_flake_lock("rev-D", "sha256-hash-D=", "other-D");
    h.set_state("rule-rev-D:primary", "cache-miss");
    h.set_state("rule-rev-D:stable", "cache-miss");
    h.set_state("rule-rev-D:lkg:rev-A", "cache-miss");
    let out_d = h.run_nfu(&["update"]);
    assert!(!out_d.status.success(), "Attempt D should fail");
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-C\""));
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), initial_head);
    assert!(!h.has_any_nfu_ref());
    assert!(h.repo_dir.join(".git/nfu/last-failure.log").exists());

    // Attempt E: primary works again -> Lock E, override removed automatically!
    h.set_next_flake_lock("rev-E", "sha256-hash-E=", "other-E");
    let out_e = h.run_nfu(&["update"]);
    assert!(
        out_e.status.success(),
        "Attempt E failed: {}",
        String::from_utf8_lossy(&out_e.stderr)
    );
    let stdout_e = String::from_utf8_lossy(&out_e.stdout);
    assert!(stdout_e.contains("[removed] qutebrowser"));
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-E\""));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), initial_head);
    assert!(!h.has_any_nfu_ref());

    // Verify `result` symlink was never replaced or removed.
    assert_eq!(
        fs::read_link(&result_link).unwrap(),
        PathBuf::from("/nix/store/original-result-target")
    );
}

#[test]
fn custom_inputs_can_swap_roles_without_reusing_the_previous_primary_history() {
    let h = TestHarness::new("custom-inputs");
    let path = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&path)
        .unwrap()
        .replace("primary = \"nixpkgs\"", "primary = \"rolling\"")
        .replace("secondary = \"nixpkgs-stable\"", "secondary = \"release\"")
        .replace(
            "[fallback]\nenable = true",
            "[fallback]\nenable = true\norder = [\"primary\", \"secondary\", \"last_known_good\"]",
        );
    fs::write(&path, &config).unwrap();
    h.git(&["commit", "-am", "test: configure custom inputs"]);
    for rev in ["A", "B", "C"] {
        let mut lock: serde_json::Value =
            serde_json::from_str(&make_flake_lock(rev, "sha256-custom=", rev)).unwrap();
        let inputs = &mut lock["nodes"]["root"]["inputs"];
        let map = inputs.as_object_mut().unwrap();
        let rolling = map.remove("nixpkgs").unwrap();
        let release = map.remove("nixpkgs-stable").unwrap();
        map.insert("rolling".into(), rolling);
        map.insert("release".into(), release);
        h.set_state(
            "next-flake.lock",
            &serde_json::to_string_pretty(&lock).unwrap(),
        );
        if rev != "A" {
            h.set_state(&format!("rule-{rev}:primary"), "cache-miss");
        }
        if rev == "C" {
            fs::write(
                &path,
                config
                    .replace(r#"primary = "rolling""#, r#"primary = "release""#)
                    .replace(r#"secondary = "release""#, r#"secondary = "rolling""#)
                    .replace(
                        r#"order = ["primary", "secondary", "last_known_good"]"#,
                        r#"order = ["primary", "last_known_good", "secondary"]"#,
                    ),
            )
            .unwrap();
            h.git(&["commit", "-am", "test: swap inputs"]);
        }
        let out = h.run_nfu(&["update"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let lock: serde_json::Value = serde_json::from_str(&h.read_nfu_lock()).unwrap();
        if rev == "B" {
            assert_eq!(lock["overrides"]["qutebrowser"]["input"], "release");
        } else if rev == "C" {
            assert_eq!(lock["overrides"]["qutebrowser"]["input"], "rolling");
        }
    }
}

#[test]
fn unchanged_lock_removes_override_when_cache_catches_up() {
    let h = TestHarness::new("unchanged-lock");
    let head_before = h.git(&["rev-parse", "HEAD"]);
    h.set_next_flake_lock("rev-B", "sha256-hash-B=", "other-B");
    h.set_state("rule-rev-B:primary", "cache-miss");
    let out1 = h.run_nfu(&["update"]);
    assert!(out1.status.success());
    assert!(h.read_nfu_lock().contains("last-known-good"));

    // Now cache catches up for rev-B while flake.lock stays identical!
    h.clear_state("rule-rev-B:primary");
    let out2 = h.run_nfu(&["update"]);
    assert!(
        out2.status.success(),
        "update with unchanged lock failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), head_before);
}

#[test]
fn plan_is_strictly_read_only() {
    let h = TestHarness::new("plan");
    let head_before = h.git(&["rev-parse", "HEAD"]);
    h.set_next_flake_lock("rev-P", "sha256-hash-P=", "other-P");
    h.set_state("rule-rev-P:primary", "cache-miss");

    let out = h.run_nfu(&["plan", "-v"]);
    assert!(
        out.status.success(),
        "plan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("batch dry-run:"));
    assert!(stderr.contains("resolved via nixpkgs-stable"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("[opened] qutebrowser"));
    assert!(stdout.contains("nixpkgs"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), head_before);
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-init\""));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    assert!(!h.has_any_nfu_ref());
    assert!(!h.repo_dir.join(".git/nfu/history.jsonl").exists());
}

#[test]
fn retry_handles_external_lock_and_preserves_working_tree_on_failure() {
    let h = TestHarness::new("retry");
    let head_before = h.git(&["rev-parse", "HEAD"]);
    // Simulate external `nix flake update` that broke both primary and stable.
    fs::write(
        h.repo_dir.join("flake.lock"),
        make_flake_lock("rev-broken", "sha256-broken=", "other-broken"),
    )
    .unwrap();
    fs::write(h.repo_dir.join("notes.txt"), "local-work\n").unwrap();
    h.set_state("rule-rev-broken:primary", "cache-miss");
    h.set_state("rule-rev-broken:stable", "cache-miss");
    h.set_state("rule-rev-broken:lkg:rev-init", "cache-miss");

    let out = h.run_nfu(&["retry"]);
    assert!(
        !out.status.success(),
        "retry should fail when all origins fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Working directory"));
    // Edited lock and local files remain completely intact, diagnostic saved, no refs created.
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-broken\""));
    assert_eq!(
        fs::read_to_string(h.repo_dir.join("notes.txt")).unwrap(),
        "local-work\n"
    );
    assert!(h.repo_dir.join(".git/nfu/last-failure.log").exists());
    assert!(!h.has_any_nfu_ref());

    // Now stable starts working for rev-broken -> retry writes stable override without committing.
    h.clear_state("rule-rev-broken:stable");
    let out2 = h.run_nfu(&["retry"]);
    assert!(
        out2.status.success(),
        "retry should succeed once stable works: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(h.read_nfu_lock().contains("\"input\": \"nixpkgs-stable\""));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), head_before);
    assert!(h.repo_dir.join(".git/nfu/history.jsonl").exists());
    assert!(!h.repo_dir.join(".git/nfu/last-failure.log").exists());
}

#[test]
fn network_error_and_local_module_error_abort_without_fallback() {
    let h = TestHarness::new("errors");
    h.set_next_flake_lock("rev-N", "sha256-hash-N=", "other-N");

    // 1. Network warning on exit 0 must abort as inconclusive, never switching to stable.
    h.set_state("network-error", "1");
    let out_net = h.run_nfu(&["update"]);
    assert!(!out_net.status.success());
    let err_net = String::from_utf8_lossy(&out_net.stderr);
    assert!(err_net.to_ascii_lowercase().contains("network"));
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-init\""));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    h.clear_state("network-error");

    // 2. Local module syntax error must abort immediately without blaming any package.
    h.set_state("fail-local-module", "1");
    let out_mod = h.run_nfu(&["update"]);
    assert!(!out_mod.status.success());
    let err_mod = String::from_utf8_lossy(&out_mod.stderr);
    assert!(err_mod.to_ascii_lowercase().contains("local module"));
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-init\""));
}

#[test]
fn verbose_build_in_pipe_preserves_network_diagnostic_and_aborts_fallback() {
    let h = TestHarness::new("verbose-network");
    // Seed initial history so update does not run bootstrap baseline first.
    let seed = h.run_nfu(&["retry"]);
    assert!(seed.status.success());
    h.set_next_flake_lock("rev-N", "sha256-hash-N=", "other-N");
    h.set_state("rule-rev-N:primary", "cache-miss");
    h.set_state("build-rev-N:primary", "network");
    let config_path = h.repo_dir.join("nfu.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[packages.policy.qutebrowser]\nallow_local_build = true\n");
    fs::write(config_path, config).unwrap();

    let before = h.read_flake_lock();
    let out = h.run_nfu(&["update", "-v"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stderr.contains("network error building"), "{stderr}");
    assert!(
        stderr.contains("Couldn't resolve host name (6)"),
        "{stderr}"
    );
    assert!(
        stdout.contains("checking substituter for rev-N:primary"),
        "{stdout}"
    );
    assert!(!stderr.contains("Probing fallback"), "{stderr}");
    assert_eq!(h.read_flake_lock(), before);
    assert!(!h.read_nfu_lock().contains("qutebrowser"));

    let log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
    assert!(log.contains("Classification: NetworkInconclusive"), "{log}");
    assert!(log.contains("Couldn't resolve host name (6)"), "{log}");
    assert!(log.contains("build ended without a cache result"), "{log}");
    assert!(
        log.contains("checking substituter for rev-N:primary"),
        "{log}"
    );
}

#[test]
fn sigint_and_sigterm_cleanup_the_isolated_worktree() {
    for signal in ["-INT", "-TERM"] {
        let h = TestHarness::new("interrupt");
        h.set_state("block-update", "1");
        let mut child = h
            .nfu_command(&["plan", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let marker = h.state_dir.join("active-worktree");
        let start = Instant::now();
        let worktree = loop {
            if let Ok(path) = fs::read_to_string(&marker)
                && !path.trim().is_empty()
            {
                break PathBuf::from(path.trim());
            }
            if start.elapsed() > Duration::from_secs(10) || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!(
                    "isolated worktree was not created: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            Command::new("kill")
                .args([signal, &child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("nfu did not exit after {signal}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains("interrupt"), "{stderr}");
        assert!(
            !worktree.parent().unwrap().exists(),
            "{} still exists",
            worktree.display()
        );
        assert!(
            !h.git(&["worktree", "list", "--porcelain"])
                .contains("nfu-worktree-")
        );
    }
}

#[test]
fn rollback_handles_uncommitted_and_committed_locks_without_committing() {
    let h = TestHarness::new("rollback");
    let head0 = h.git(&["rev-parse", "HEAD"]).trim().to_string();

    // 1. Update writes locks to working tree (no commit) and records history.
    h.set_next_flake_lock("rev-NC", "sha256-hash-NC=", "other-NC");
    h.set_state("rule-rev-NC:primary", "cache-miss");
    let out_u1 = h.run_nfu(&["update"]);
    assert!(
        out_u1.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&out_u1.stderr)
    );
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head0);
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-NC\""));
    assert!(h.read_nfu_lock().contains("last-known-good"));
    // Rollback uncommitted changes restores both files together from HEAD.
    let out_rb_u = h.run_nfu(&["rollback", "--all"]);
    assert!(out_rb_u.status.success());
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-init\""));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head0);

    // 2. User commits locks with any message (even mixed with other files) ->
    // rollback --input other reverts other + child_other in working tree, keeping nixpkgs + nfu.lock.
    let out_u2 = h.run_nfu(&["update"]);
    assert!(out_u2.status.success());
    fs::write(h.repo_dir.join("notes.txt"), "mixed commit\n").unwrap();
    h.git(&["add", "-A"]);
    h.git(&["commit", "-m", "feat: custom user commit with locks"]);
    let head1 = h.git(&["rev-parse", "HEAD"]).trim().to_string();

    let out_rb_one = h.run_nfu(&["rollback", "--input", "other"]);
    assert!(
        out_rb_one.status.success(),
        "rollback --input other failed: {}",
        String::from_utf8_lossy(&out_rb_one.stderr)
    );
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head1);
    let lock_after_one = h.read_flake_lock();
    assert!(lock_after_one.contains("\"rev\": \"rev-NC\""));
    assert!(lock_after_one.contains("\"rev\": \"other-init\""));
    assert!(lock_after_one.contains("\"rev\": \"child-other-init\""));
    assert!(h.read_nfu_lock().contains("last-known-good"));
    h.git(&["commit", "-am", "chore: keep partial rollback"]);

    // 3. After another lock update + a later unrelated commit, rollback --all finds the last
    // lock-modifying commit and restores both locks to its parent in the working tree.
    h.set_next_flake_lock("rev-R2", "sha256-hash-R2=", "other-R2");
    let out_r2 = h.run_nfu(&["update"]);
    assert!(out_r2.status.success());
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    h.git(&["commit", "-am", "chore: bump to rev-R2"]);
    fs::write(h.repo_dir.join("notes.txt"), "later unrelated edit\n").unwrap();
    h.git(&["commit", "-am", "docs: unrelated commit after lock update"]);
    let head3 = h.git(&["rev-parse", "HEAD"]).trim().to_string();

    let out_rb_all = h.run_nfu(&["rollback", "--all", "--json"]);
    assert!(
        out_rb_all.status.success(),
        "{}",
        String::from_utf8_lossy(&out_rb_all.stderr)
    );
    let rb_json: serde_json::Value = serde_json::from_slice(&out_rb_all.stdout).unwrap();
    assert_eq!(rb_json["mode"], "previous-lock");
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head3);
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-NC\""));
    assert!(h.read_nfu_lock().contains("last-known-good"));
    assert!(!h.has_any_nfu_ref());
}

#[test]
fn init_scaffolds_nfu_toml_and_nfu_lock() {
    let h = TestHarness::new("init");
    fs::remove_file(h.repo_dir.join("nfu.toml")).unwrap();
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(Path::new(&h.repo_dir.join("nfu.toml")).exists());
    assert!(Path::new(&h.repo_dir.join("nfu.lock")).exists());
    let toml = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    assert!(toml.contains("[targets.\"lambda\"]"));
    assert!(toml.contains("primary = \"nixpkgs\""));
    assert!(toml.contains("secondary = \"nixpkgs-stable\""));
    assert!(toml.contains("mode = \"auto\""));

    fs::remove_file(h.repo_dir.join("flake.lock")).unwrap();
    let out_exp = h.run_nfu(&["init", "--mode", "explicit", "--force"]);
    assert!(out_exp.status.success());
    let toml_exp = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    assert!(toml_exp.contains(r#"secondary = """#));
    assert!(toml_exp.contains("mode = \"explicit\""));
    assert!(String::from_utf8_lossy(&out_exp.stdout).contains("include = []"));
}

#[test]
fn auto_mode_works_without_nix_module_and_explicit_empty_warns() {
    let h = TestHarness::new("auto-and-warn");
    // 1. mode = "auto" in nfu.toml WITHOUT programs.nfu module discovers packages via standalone eval.
    fs::write(
        h.repo_dir.join("nfu.toml"),
        r#"version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
checks = true

[packages]
mode = "auto"
exclude = []
"#,
    )
    .unwrap();
    h.git(&["add", "nfu.toml"]);
    h.git(&["commit", "-m", "chore: switch to standalone auto mode"]);

    h.set_next_flake_lock("rev-AUTO", "sha256-hash-AUTO=", "other-AUTO");
    h.set_state("rule-rev-AUTO:primary", "cache-miss");
    let out_plan = h.run_nfu(&["plan"]);
    assert!(
        out_plan.status.success(),
        "standalone auto plan failed: {}",
        String::from_utf8_lossy(&out_plan.stderr)
    );
    assert!(String::from_utf8_lossy(&out_plan.stdout).contains("[opened] qutebrowser"));

    // 2. mode = "explicit" with empty include = [] emits a clear warning note.
    fs::write(
        h.repo_dir.join("nfu.toml"),
        r#"version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
checks = true

[packages]
mode = "explicit"
include = []
"#,
    )
    .unwrap();
    h.git(&["add", "nfu.toml"]);
    h.git(&["commit", "-m", "chore: empty explicit list"]);

    let out_empty = h.run_nfu(&["plan"]);
    assert!(out_empty.status.success());
    assert!(String::from_utf8_lossy(&out_empty.stdout).contains("empty include list"));
}

#[test]
fn toctou_aborts_if_base_repo_changes_during_validation() {
    let h = TestHarness::new("toctou");
    // Seed initial history so bootstrap doesn't trigger the hook prematurely.
    let seed = h.run_nfu(&["retry"]);
    assert!(seed.status.success());

    // Replace fake nix with one that mutates the main repo's flake.lock mid-build to simulate concurrent edits.
    let nix_path = h.bin_dir.join("nix");
    let orig = fs::read_to_string(&nix_path).unwrap();
    let hook = format!(
        "      # Actual full or package build\n      if echo \"$all_args\" | grep -q \"toplevel\"; then\n        printf 'concurrent-edit\\n' >> \"{}/flake.lock\"\n      fi\n",
        h.repo_dir.display()
    );
    let patched = orig.replace("      # Actual full or package build\n", &hook);
    fs::write(&nix_path, patched).unwrap();

    h.set_next_flake_lock("rev-T", "sha256-hash-T=", "other-T");
    let out = h.run_nfu(&["update"]);
    assert!(!out.status.success(), "TOCTOU check should abort promotion");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("changed concurrently"));
    // Concurrent edit in main repo was NOT overwritten!
    assert!(h.read_flake_lock().contains("concurrent-edit"));
    assert!(!h.has_any_nfu_ref());
}

#[test]
fn rollback_restores_flake_lock_when_nfu_lock_write_fails() {
    struct RestoreDirMode(PathBuf);
    impl Drop for RestoreDirMode {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let h = TestHarness::new("rollback-restore");
    let locks_dir = h.repo_dir.join("locks");
    let locks_file = locks_dir.join("nfu.lock");
    fs::create_dir_all(&locks_dir).unwrap();
    fs::write(
        &locks_file,
        "{\n  \"overrides\": {},\n  \"version\": 1\n}\n",
    )
    .unwrap();
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let config_path = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        config.replace("lock_file = \"nfu.lock\"", "lock_file = \"locks/nfu.lock\""),
    )
    .unwrap();
    h.git(&["add", "-A"]);
    h.git(&["commit", "-m", "chore: move nfu lock under locks/"]);

    h.set_next_flake_lock("rev-RB", "sha256-hash-RB=", "other-RB");
    h.set_state("rule-rev-RB:primary", "cache-miss");
    let out_upd = h.run_nfu(&["update"]);
    assert!(
        out_upd.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&out_upd.stderr)
    );

    let pre_flake = h.read_flake_lock();
    let pre_nfu = fs::read_to_string(&locks_file).unwrap();
    let pre_head = h.git(&["rev-parse", "HEAD"]).trim().to_string();
    assert!(pre_flake.contains("\"rev\": \"rev-RB\""));
    assert!(pre_nfu.contains("last-known-good"));

    let _restore_guard = RestoreDirMode(locks_dir.clone());
    fs::set_permissions(&locks_dir, fs::Permissions::from_mode(0o555)).unwrap();

    let out_rb = h.run_nfu(&["rollback", "--all"]);
    assert!(
        !out_rb.status.success(),
        "rollback --all should fail when locks/ is read-only"
    );

    assert_eq!(h.read_flake_lock(), pre_flake);
    assert_eq!(fs::read_to_string(&locks_file).unwrap(), pre_nfu);
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), pre_head);
    assert!(!h.has_any_nfu_ref());
}

#[test]
fn update_mirrors_uncommitted_tracked_edits_and_newly_staged_files() {
    let h = TestHarness::new("update-working-tree");
    let head_before = h.git(&["rev-parse", "HEAD"]).trim().to_string();

    // Create and commit a tracked package list without fclones.
    fs::write(h.repo_dir.join("packages.txt"), "qutebrowser\n").unwrap();
    h.git(&["add", "packages.txt"]);
    h.git(&["commit", "-m", "chore: track packages list"]);
    let head_after_base = h.git(&["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(head_before, head_after_base);

    // 1. Modify tracked nfu.toml (switch to auto) and packages.txt (add fclones) WITHOUT committing.
    let toml_path = h.repo_dir.join("nfu.toml");
    let toml = fs::read_to_string(&toml_path).unwrap();
    fs::write(
        &toml_path,
        toml.replace(
            "mode = \"explicit\"\ninclude = [\"qutebrowser\"]",
            "mode = \"auto\"\nexclude = []",
        ),
    )
    .unwrap();
    fs::write(h.repo_dir.join("packages.txt"), "qutebrowser\nfclones\n").unwrap();

    // 2. Stage a brand-new file (`git add staged-module.nix`) — index is dirty!
    fs::write(h.repo_dir.join("staged-module.nix"), "staged-content").unwrap();
    h.git(&["add", "staged-module.nix"]);
    h.set_state("inspect-staged", "1");

    // 3. Make fclones cache-miss on candidate rev-W so nfu must discover it and pin fallback.
    h.set_next_flake_lock("rev-W", "sha256-hash-W=", "other-W");
    h.set_state("rule-rev-W:fclones:primary", "cache-miss");

    let out = h.run_nfu(&["update", "--json"]);
    assert!(
        out.status.success(),
        "update with uncommitted/staged edits failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid update JSON");
    assert_eq!(report["promoted"], true);
    assert!(report.get("committedSha").is_none());
    assert!(report.get("validatedRefUpdated").is_none());
    assert!(
        report["activeOverrides"]["fclones"].is_object(),
        "expected fclones discovered from uncommitted edit, got: {report}"
    );
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-W\""));
    assert!(h.read_nfu_lock().contains("\"fclones\""));
    // No commit created, no Git ref written, staged file still staged, history recorded.
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head_after_base);
    assert!(!h.has_any_nfu_ref());
    assert!(h.repo_dir.join(".git/nfu/history.jsonl").exists());
    assert!(
        h.git(&["diff", "--cached", "--name-only"])
            .contains("staged-module.nix")
    );
}

#[test]
fn sequential_input_updates_before_commit_preserve_previous_edits() {
    let h = TestHarness::new("sequential-inputs");
    let head_before = h.git(&["rev-parse", "HEAD"]).trim().to_string();
    h.set_state("partial-update", "1");

    let out1 = h.run_nfu(&["update", "--input", "nixpkgs"]);
    assert!(
        out1.status.success(),
        "first input update failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let lock1 = h.read_flake_lock();
    assert!(lock1.contains("\"rev\": \"rev-1\""));
    assert!(lock1.contains("\"rev\": \"other-init\""));

    // Second update runs immediately while flake.lock is already modified locally.
    let out2 = h.run_nfu(&["update", "--input", "other"]);
    assert!(
        out2.status.success(),
        "second input update failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let lock2 = h.read_flake_lock();
    assert!(lock2.contains("\"rev\": \"rev-1\""));
    assert!(lock2.contains("\"rev\": \"other-2\""));
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head_before);
    assert!(!h.has_any_nfu_ref());
}

#[test]
fn plan_allows_local_build_only_on_primary_not_secondary() {
    let h = TestHarness::new("plan-local-build-stable");
    let config_path = h.repo_dir.join("nfu.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[packages.policy.qutebrowser]\nallow_local_build = true\n");
    fs::write(&config_path, config).unwrap();
    h.git(&["add", "nfu.toml"]);
    h.git(&["commit", "-m", "chore: allow local build for qutebrowser"]);

    // 1. Primary cache miss with allow_local_build = true plans local build on primary with notice.
    h.set_next_flake_lock("rev-LB", "sha256-hash-LB=", "other-LB");
    h.set_state("rule-rev-LB:primary", "cache-miss");

    let out = h.run_nfu(&["plan", "--json"]);
    assert!(
        out.status.success(),
        "plan --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid plan JSON");
    assert!(
        report["activeOverrides"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
    );
    let notes = report["notes"].as_array().expect("notes array");
    assert!(
        notes.iter().any(|note| {
            let text = note.as_str().unwrap_or("");
            text.contains("permitted to build locally") && text.contains("qutebrowser")
        }),
        "expected local build note for qutebrowser, got: {notes:?}"
    );

    // 2. Secondary cache miss rejects local build even when allow_local_build = true.
    h.set_state("rule-rev-LB:primary", "eval-fail");
    h.set_state("rule-rev-LB:stable", "cache-miss");
    let out_sec = h.run_nfu(&["plan", "--json"]);
    assert!(!out_sec.status.success());
    let stderr = String::from_utf8_lossy(&out_sec.stderr);
    assert!(stderr.contains("requires local build"), "{stderr}");
}

#[test]
fn plan_isolates_single_broken_package_during_batched_dry_run() {
    let h = TestHarness::new("plan-isolate-broken");
    let config_path = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        config.replace(
            "include = [\"qutebrowser\"]",
            "include = [\"hello\", \"qutebrowser\"]",
        ),
    )
    .unwrap();
    h.git(&["add", "nfu.toml"]);
    h.git(&["commit", "-m", "chore: manage hello and qutebrowser"]);

    h.set_next_flake_lock("rev-ISO", "sha256-hash-ISO=", "other-ISO");
    h.set_state("rule-rev-ISO:primary", "eval-fail");

    let out = h.run_nfu(&["plan", "--json"]);
    assert!(
        out.status.success(),
        "plan --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid plan JSON");
    let overrides = report["activeOverrides"]
        .as_object()
        .expect("activeOverrides object");
    assert_eq!(
        overrides.len(),
        1,
        "expected only qutebrowser override: {overrides:?}"
    );
    assert_eq!(overrides["qutebrowser"]["input"], "nixpkgs-stable");
    assert_eq!(overrides["qutebrowser"]["reason"], "eval-failure");
    assert!(!overrides.contains_key("hello"));
}

#[test]
fn plan_replaces_tracked_links_without_touching_their_referents() {
    let h = TestHarness::new("link-overlay");
    let external = h.root.join("sample");
    fs::write(&external, "before").unwrap();
    let link = h.repo_dir.join(" configuração\n.nix ");
    std::os::unix::fs::symlink(&external, &link).unwrap();
    let removed = h.repo_dir.join("deleted");
    let changed = h.repo_dir.join("changed");
    fs::write(&changed, "file").unwrap();
    std::os::unix::fs::symlink("dangling", &removed).unwrap();
    h.git(&["add", "."]);
    h.git(&["commit", "-m", "test: track a symlink"]);
    fs::remove_file(&removed).unwrap();
    fs::remove_file(&changed).unwrap();
    std::os::unix::fs::symlink("missing", &changed).unwrap();
    h.set_state("inspect-overlay", "1");
    fs::remove_file(&link).unwrap();
    fs::write(&link, "after").unwrap();
    h.set_next_flake_lock("rev-P", "sha256-hash-P=", "other-P");
    let out = h.run_nfu(&["plan", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&external).unwrap(), "before");
    assert_eq!(fs::read_to_string(&link).unwrap(), "after");
}

#[test]
fn lock_paths_must_stay_inside_the_checkout() {
    let h = TestHarness::new("lock-path");
    let external = h.root.join("outside.lock");
    let original = h.read_nfu_lock();
    fs::write(&external, &original).unwrap();
    let toml = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&toml).unwrap();
    std::os::unix::fs::symlink(&h.root, h.repo_dir.join("outside")).unwrap();
    for path in [
        external.to_str().unwrap(),
        "../outside.lock",
        "./flake.lock",
        ".git/config",
        "outside/outside.lock",
    ] {
        fs::write(&toml, config.replace("nfu.lock", path)).unwrap();
        let out = h.run_nfu(&["retry", "--json"]);
        assert_eq!(out.status.code(), Some(1), "{path}");
        assert!(out.stdout.is_empty());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("lock_file") || error.contains("symbolic link"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&external).unwrap(), original);
    }
    fs::write(&toml, config.replace("nfu.lock", "./locks/nfu.lock")).unwrap();
    let out = h.run_nfu(&["status", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["lockPresent"], false);
}

#[test]
fn init_searches_other_sections_and_rejects_unknown_targets_before_writing() {
    let h = TestHarness::new("preferred");
    let original = h.read_nfu_lock();
    let out = h.run_nfu(&["init", "--force", "--target", "bogus"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("lambda"));
    assert_eq!(h.read_nfu_lock(), original);
    assert!(h.git(&["status", "--porcelain"]).is_empty());
    let out = h.run_nfu(&["init", "--force", "--target", "home", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["attr"], "homeConfigurations.home");
    h.set_state("show-error", "1");
    let out = h.run_nfu(&["init", "--force", "--target", "fallback", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        report["discoveryWarning"]
            .as_str()
            .unwrap()
            .contains("nixosConfigurations.fallback")
    );
}

#[test]
fn diagnostics_identify_the_file_and_missing_lock() {
    let h = TestHarness::new("diagnostics");
    let toml = h.repo_dir.join("nfu.toml");
    let original = fs::read_to_string(&toml).unwrap();
    fs::write(&toml, original.replace("mode =", "modde =")).unwrap();
    let out = h.run_nfu(&["status", "--json"]);
    let message = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        message.contains("nfu.toml") && message.contains("modde"),
        "{message}"
    );
    fs::write(&toml, original).unwrap();
    fs::write(h.repo_dir.join("nfu.lock"), "{").unwrap();
    let out = h.run_nfu(&["status", "--json"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("nfu.lock"));
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["lockPresent"], false);
}

#[test]
fn lock_symlink_in_head_is_rejected_even_with_a_regular_local_lock() {
    let h = TestHarness::new("head-lock-link");
    let lock = h.repo_dir.join("nfu.lock");
    let external = h.root.join("external");
    let contents = h.read_nfu_lock();
    fs::write(&external, &contents).unwrap();
    fs::remove_file(&lock).unwrap();
    std::os::unix::fs::symlink(&external, &lock).unwrap();
    h.git(&["commit", "-am", "test: track link as lock"]);
    let out = h.run_nfu(&["init", "--force"]);
    assert_eq!(out.status.code(), Some(1));
    fs::remove_file(&lock).unwrap();
    fs::write(&lock, &contents).unwrap();
    h.set_next_flake_lock("rev-P", "sha256-hash-P=", "other-P");
    let out = h.run_nfu(&["plan", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(external).unwrap(), contents);
}

#[test]
fn cli_help_and_json_keep_usage_errors_separate() {
    let h = TestHarness::new("cli-help");
    for (args, hint) in [
        (vec![], "Environment:"),
        (vec!["-h"], "FLAKE"),
        (vec!["--help"], "Exit codes:"),
        (vec!["rollback", "--help"], "discards"),
        (vec!["update", "--help"], "repeatable"),
    ] {
        let out = h.run_nfu(&args);
        assert!(out.status.success(), "{args:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(hint), "expected {hint:?} in:\n{stdout}");
    }
    let short_help = String::from_utf8_lossy(&h.run_nfu(&[]).stdout).into_owned();
    assert!(!short_help.contains("Exit codes:"), "{short_help}");

    let out = h.run_nfu(&["-v"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("-V"));
    for removed in [
        vec!["update", "--no-commit"],
        vec!["retry", "--no-commit"],
        vec!["rollback", "--to-validated"],
        vec!["rollback", "--no-commit"],
    ] {
        let out = h.run_nfu(&removed);
        assert_eq!(out.status.code(), Some(2), "{removed:?}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn cyclic_follows_in_flake_lock_fails_cleanly_without_worktree_leak() {
    let h = TestHarness::new("cyclic-follows");
    fs::write(
        h.repo_dir.join("flake.lock"),
        r#"{
  "nodes": {
    "root": { "inputs": { "a": ["b"], "b": ["a"] } }
  },
  "root": "root",
  "version": 7
}
"#,
    )
    .unwrap();
    let out = h.run_nfu(&["plan", "--input", "a"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cyclic follows")
            || String::from_utf8_lossy(&out.stderr).contains("not found in flake.lock"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(h.git(&["worktree", "list"]).lines().count(), 1);
}

#[test]
fn plan_and_update_reject_flag_like_and_nonexistent_inputs() {
    let h = TestHarness::new("input-validation");
    h.set_state("check-update-inputs", "1");

    for args in [
        vec!["plan", "--input=--version"],
        vec!["plan", "--input", ""],
        vec!["update", "--input=--help"],
    ] {
        let out = h.run_nfu(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("invalid input name"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let out = h.run_nfu(&["plan", "--input", "nonexistent-foo"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("'nonexistent-foo' does not match any input of this flake"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn init_discovers_opaque_home_configurations_and_honors_umask() {
    let h = TestHarness::new("opaque-home-init");
    h.set_state("show-opaque-home", "1");

    let out = h.run_nfu(&[
        "init",
        "--force",
        "--target",
        "erik@lambda",
        "--mode",
        "explicit",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["target"], "erik@lambda");
    assert_eq!(report["type"], "home-manager");
    assert_eq!(report["attr"], "homeConfigurations.\"erik@lambda\"");
    assert_eq!(report["baselineValidated"], false);
    assert!(report["discoveryWarning"].is_null());

    // Verify permissions on newly created files honor umask (not stuck at 0600).
    fs::remove_file(h.repo_dir.join("nfu.toml")).unwrap();
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["init", "--target", "erik@lambda", "--mode", "explicit"]);
    assert!(out.status.success());
    let mode_toml = fs::metadata(h.repo_dir.join("nfu.toml"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let mode_lock = fs::metadata(h.repo_dir.join("nfu.lock"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode_toml, mode_lock);
    assert_ne!(
        mode_toml & 0o044,
        0,
        "expected readable mode, got {mode_toml:o}"
    );
}

#[test]
fn init_respects_run_lock_and_rejects_empty_input_and_toml_symlink() {
    let h = TestHarness::new("init-lock-and-validation");

    // 1. init --force must fail when another instance holds run.lock.
    let lock_dir = h.repo_dir.join(".git/nfu");
    fs::create_dir_all(&lock_dir).unwrap();
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_dir.join("run.lock"))
        .unwrap();
    lock_file.try_lock().unwrap();
    let out = h.run_nfu(&["init", "--force"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another nfu instance is already running"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(lock_file);

    // 2. nfu.lock with empty source="input" must fail status.
    let orig_lock = h.read_nfu_lock();
    fs::write(
        h.repo_dir.join("nfu.lock"),
        r#"{"version":1,"overrides":{"hello":{"source":"input","input":""}}}"#,
    )
    .unwrap();
    let out = h.run_nfu(&["status"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("non-empty 'input'"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::write(h.repo_dir.join("nfu.lock"), &orig_lock).unwrap();

    // 3. Symlinked nfu.toml must be rejected in load_config (status).
    let ext_toml = h.root.join("external.toml");
    fs::copy(h.repo_dir.join("nfu.toml"), &ext_toml).unwrap();
    fs::remove_file(h.repo_dir.join("nfu.toml")).unwrap();
    symlink(&ext_toml, h.repo_dir.join("nfu.toml")).unwrap();
    let out = h.run_nfu(&["status"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("symbolic links are not allowed"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn successful_update_clears_stale_failure_diagnostic_and_rollback_recovers_deleted_flake_lock() {
    let h = TestHarness::new("diag-and-deleted-lock");

    // Seed a stale diagnostic log via a failed update.
    h.set_state("fail-local-module", "1");
    let failed = h.run_nfu(&["plan"]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(h.repo_dir.join(".git/nfu/last-failure.log").exists());

    // Subsequent successful update must clear last-failure.log.
    h.clear_state("fail-local-module");
    h.set_next_flake_lock("rev-OK", "sha256-hash-OK=", "other-OK");
    let ok = h.run_nfu(&["update"]);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(!h.repo_dir.join(".git/nfu/last-failure.log").exists());

    // Deleting tracked flake.lock can be recovered with `nfu rollback`.
    h.git(&["commit", "-am", "chore: commit updated locks"]);
    let expected = h.read_flake_lock();
    fs::remove_file(h.repo_dir.join("flake.lock")).unwrap();
    let rb = h.run_nfu(&["rollback"]);
    assert!(
        rb.status.success(),
        "{}",
        String::from_utf8_lossy(&rb.stderr)
    );
    assert_eq!(h.read_flake_lock(), expected);
}

fn archive_fixture() -> TestHarness {
    let h = TestHarness::new("archive");
    let config = h.repo_dir.join("nfu.toml");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        original.replace(
            "[fallback]\nenable = true",
            "[fallback]\nenable = true\norder = [\"primary\", \"cache:https://cache.nixos.org\", \"last_known_good\"]",
        ),
    )
    .unwrap();
    h.git(&["commit", "-am", "test: opt into archived releases"]);
    let curl = h.bin_dir.join("curl");
    fs::write(&curl, r#"#!/bin/sh
for url do :; done
case "$url" in
  *bbbbbbbbbbbb/git-revision) echo bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb ;;
  *cccccccccccc/git-revision) echo cccccccccccccccccccccccccccccccccccccccc ;;
  *aaaaaaaaaaaa/git-revision) echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ;;
  *list-type=2*)
    echo '<ListBucketResult><IsTruncated>false</IsTruncated>
    <CommonPrefixes><Prefix>nixos/unstable/nixos-26.11pre103.aaaaaaaaaaaa/</Prefix></CommonPrefixes>
    <CommonPrefixes><Prefix>nixos/unstable/nixos-26.11pre101.cccccccccccc/</Prefix></CommonPrefixes>
    <CommonPrefixes><Prefix>nixos/unstable/nixos-26.11pre102.bbbbbbbbbbbb/</Prefix></CommonPrefixes></ListBucketResult>' ;;
  *) echo "unexpected archive URL $url" >&2; exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
    let rev = "a".repeat(40);
    let mut candidate: serde_json::Value =
        serde_json::from_str(&make_flake_lock(&rev, "sha256-new=", "other-A")).unwrap();
    candidate["nodes"]["nixpkgs_3"]["original"] = serde_json::json!({"type":"github","owner":"NixOS","repo":"nixpkgs","ref":"nixos-unstable"});
    h.set_state(
        "next-flake.lock",
        &serde_json::to_string_pretty(&candidate).unwrap(),
    );
    h.set_state("archive", "1");
    h.set_state(&format!("rule-{rev}:primary"), "cache-miss");
    h
}

#[test]
fn archive_requires_remote_dependencies_and_validates_before_reusing_a_pin() {
    let h = archive_fixture();
    let before = h.read_flake_lock();
    let preview = h.run_nfu(&["plan", "-v"]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert_eq!(before, h.read_flake_lock());
    assert!(!h.has_any_nfu_ref());
    let diagnostics = String::from_utf8_lossy(&preview.stderr);
    assert!(
        diagnostics.contains("python3.14-pykeepass"),
        "{diagnostics}"
    );
    let queries = fs::read_to_string(h.state_dir.join("queries")).unwrap();
    assert_eq!(queries.lines().count(), 2);
    assert!(queries.lines().next().unwrap().contains("bbbbbbbbbbbb"));
    let update = h.run_nfu(&["update"]);
    assert!(
        update.status.success(),
        "{}",
        String::from_utf8_lossy(&update.stderr)
    );
    let lock = h.read_nfu_lock();
    assert!(
        lock.contains(r#""source": "release""#) && lock.contains(&"c".repeat(40)),
        "{lock}"
    );
    let path = h.repo_dir.join("nfu.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace(r#""cache:https://cache.nixos.org", "#, ""),
    )
    .unwrap();
    h.git(&["commit", "-am", "test: only local history"]);
    h.set_next_flake_lock("rev-D", "sha256-d=", "other-D");
    h.set_state("rule-rev-D:primary", "cache-miss");
    let later = h.run_nfu(&["update"]);
    assert!(
        later.status.success(),
        "{}",
        String::from_utf8_lossy(&later.stderr)
    );
    let reused = h.read_nfu_lock();
    assert!(
        reused.contains("last-known-good") && reused.contains(&"c".repeat(40)),
        "{reused}"
    );
}

#[test]
fn inconclusive_release_queries_and_unused_overlay_abort_promotion() {
    let h = archive_fixture();
    let locks = (h.read_flake_lock(), h.read_nfu_lock());
    for flag in ["inconclusive", "ignore-overlay"] {
        h.set_state(flag, "1");
        let out = h.run_nfu(&["update"]);
        assert!(!out.status.success(), "{flag}");
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
        h.clear_state(flag);
    }
}

#[test]
fn combined_build_failure_reports_original_test_and_keeps_approval() {
    let h = archive_fixture();
    let initial = h.run_nfu(&["update"]);
    assert!(
        initial.status.success(),
        "{}",
        String::from_utf8_lossy(&initial.stderr)
    );
    let baseline = (h.read_flake_lock(), h.read_nfu_lock());
    let ledger = h.repo_dir.join(".git/nfu/history.jsonl");
    let before = fs::read(&ledger).unwrap();
    h.set_state("otp-test", "1");
    let result = h.run_nfu(&["update"]);
    assert!(!result.status.success());
    let summary = String::from_utf8_lossy(&result.stderr);
    for term in [
        "test_decode_secret",
        "80 bits after decoding",
        "python3.14-pykeepass",
        "qutebrowser",
        "system-lambda",
    ] {
        assert!(summary.contains(term), "{summary}");
    }
    let log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
    assert!(log.contains("Command:") && log.contains("test_decode_secret"));
    assert_eq!(baseline, (h.read_flake_lock(), h.read_nfu_lock()));
    assert_eq!(before, fs::read(&ledger).unwrap());
    assert!(!h.has_any_nfu_ref());
}

#[test]
fn healthy_candidate_clears_release_without_querying_the_index() {
    let h = archive_fixture();
    let first = h.run_nfu(&["update"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(h.read_nfu_lock().contains("release"));
    let curl = h.bin_dir.join("curl");
    fs::write(curl, "#!/bin/sh\nexit 1\n").unwrap();
    h.clear_state(&format!("rule-{}:primary", "a".repeat(40)));
    let second = h.run_nfu(&["update"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
}

#[test]
fn release_update_records_history_without_committing_or_creating_refs() {
    let h = archive_fixture();
    let before = h.git(&["rev-parse", "HEAD"]);
    let result = h.run_nfu(&["update"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(h.read_nfu_lock().contains("release"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), before);
    assert!(!h.has_any_nfu_ref());
    assert!(h.repo_dir.join(".git/nfu/history.jsonl").exists());
}

#[test]
fn git_rm_cached_and_index_states_mirror_into_worktree() {
    let h = TestHarness::new("index-mirror");
    fs::write(h.repo_dir.join("local.nix"), "\"keep\"\n").unwrap();
    fs::write(h.repo_dir.join("old.nix"), "moved").unwrap();
    h.git(&["add", "local.nix", "old.nix"]);
    h.git(&["commit", "-m", "chore: track local.nix and old.nix"]);

    // 1. `git rm --cached local.nix` while local.nix stays on disk (`D ` / `??`).
    h.git(&["rm", "--cached", "local.nix"]);
    assert!(h.repo_dir.join("local.nix").exists());
    h.set_state("require-local-nix", "1");

    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out_fail = h.run_nfu(&["retry", "--json"]);
    assert_eq!(out_fail.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_fail.stderr).contains("local.nix missing"),
        "{}",
        String::from_utf8_lossy(&out_fail.stderr)
    );
    assert_eq!(fs::read(h.repo_dir.join("flake.lock")).unwrap(), pre_flake);
    assert_eq!(fs::read(h.repo_dir.join("nfu.lock")).unwrap(), pre_nfu);
    assert!(!h.repo_dir.join(".git/nfu/history.jsonl").exists());

    // 2. Verify AM, AD, and `git mv` mirror accurately into the isolated worktree.
    h.clear_state("require-local-nix");
    fs::write(h.repo_dir.join("added.nix"), "staged-only").unwrap();
    h.git(&["add", "added.nix"]);
    fs::write(h.repo_dir.join("added.nix"), "edited-am").unwrap();

    fs::write(h.repo_dir.join("deleted-staged.nix"), "temp").unwrap();
    h.git(&["add", "deleted-staged.nix"]);
    fs::remove_file(h.repo_dir.join("deleted-staged.nix")).unwrap();

    h.git(&["mv", "old.nix", "new.nix"]);
    h.set_state("inspect-index-states", "1");

    let out_ok = h.run_nfu(&["retry", "--json"]);
    assert!(
        out_ok.status.success(),
        "retry with index states failed: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
}

#[test]
fn worktree_tracks_untracked_lock_file_while_respecting_index_and_symlinks() {
    let h = TestHarness::new("untracked-lock-mirror");
    fs::write(h.repo_dir.join("local.nix"), "still-on-disk").unwrap();
    fs::write(h.repo_dir.join("default.nix"), "original").unwrap();
    symlink("target-a", h.repo_dir.join("link.nix")).unwrap();
    h.git(&["add", "local.nix", "default.nix", "link.nix"]);
    h.git(&["commit", "-m", "chore: add tracked files and symlink"]);

    // Untrack nfu.lock and local.nix while leaving both on disk; modify default.nix and symlink.
    h.git(&["rm", "--cached", "nfu.lock", "local.nix"]);
    fs::write(h.repo_dir.join("default.nix"), "unstaged-edit").unwrap();
    fs::remove_file(h.repo_dir.join("link.nix")).unwrap();
    symlink("target-b", h.repo_dir.join("link.nix")).unwrap();
    h.set_state("inspect-untracked-lock", "1");

    let out = h.run_nfu(&["retry", "--json"]);
    assert!(
        out.status.success(),
        "retry failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn worktree_git_diff_failure_aborts_leaving_locks_untouched() {
    let h = TestHarness::new("git-diff-fail");
    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();

    fs::write(h.repo_dir.join(".git/index"), b"corrupt-index").unwrap();

    for cmd in [
        vec!["plan", "--json"],
        vec!["update", "--json"],
        vec!["retry", "--json"],
    ] {
        let out = h.run_nfu(&cmd);
        assert_eq!(out.status.code(), Some(1), "{cmd:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("git diff") && stderr.contains("failed"),
            "{cmd:?}: {stderr}"
        );
        assert_eq!(fs::read(h.repo_dir.join("flake.lock")).unwrap(), pre_flake);
        assert_eq!(fs::read(h.repo_dir.join("nfu.lock")).unwrap(), pre_nfu);
    }
}

#[test]
fn rollback_input_resolves_node_key_collision_preserving_sibling_inputs() {
    let h = TestHarness::new("rollback-collision");
    let baseline = r#"{
  "nodes": {
    "common": {
      "locked": {
        "narHash": "sha256-common-old=",
        "owner": "example",
        "repo": "common",
        "rev": "common-old",
        "type": "github"
      }
    },
    "nixpkgs": {
      "locked": {
        "narHash": "sha256-nixpkgs=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "nixpkgs-rev",
        "type": "github"
      }
    },
    "nixpkgs-stable": {
      "locked": {
        "narHash": "sha256-stable=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "stable-rev",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs",
        "nixpkgs-stable": "nixpkgs-stable",
        "z": "common"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
    let current = r#"{
  "nodes": {
    "a": {
      "inputs": {
        "common": "common"
      },
      "locked": {
        "narHash": "sha256-a=",
        "owner": "example",
        "repo": "a",
        "rev": "a-rev",
        "type": "github"
      }
    },
    "common": {
      "locked": {
        "narHash": "sha256-common-distinct=",
        "owner": "example",
        "repo": "common",
        "rev": "common-distinct",
        "type": "github"
      }
    },
    "common_2": {
      "locked": {
        "narHash": "sha256-common-new=",
        "owner": "example",
        "repo": "common",
        "rev": "common-new",
        "type": "github"
      }
    },
    "nixpkgs": {
      "locked": {
        "narHash": "sha256-nixpkgs=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "nixpkgs-rev",
        "type": "github"
      }
    },
    "nixpkgs-stable": {
      "locked": {
        "narHash": "sha256-stable=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "stable-rev",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "a": "a",
        "nixpkgs": "nixpkgs",
        "nixpkgs-stable": "nixpkgs-stable",
        "z": "common_2"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
    fs::write(h.repo_dir.join("flake.lock"), baseline).unwrap();
    h.git(&["commit", "-am", "chore: baseline lock with z -> common"]);
    fs::write(h.repo_dir.join("flake.lock"), current).unwrap();
    h.git(&[
        "commit",
        "-am",
        "chore: add a -> common and update z -> common_2",
    ]);

    let out = h.run_nfu(&["rollback", "--input", "z", "--json"]);
    assert!(
        out.status.success(),
        "rollback --input z failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_str(&h.read_flake_lock()).unwrap();
    assert_eq!(parsed["nodes"]["root"]["inputs"]["a"], "a");
    assert_eq!(parsed["nodes"]["a"]["inputs"]["common"], "common");
    assert_eq!(
        parsed["nodes"]["common"]["locked"]["rev"],
        "common-distinct"
    );
    let z_node = parsed["nodes"]["root"]["inputs"]["z"].as_str().unwrap();
    assert_ne!(z_node, "common");
    assert_eq!(parsed["nodes"][z_node]["locked"]["rev"], "common-old");
}

#[test]
fn rollback_input_aborts_on_broken_follows_leaving_locks_unchanged() {
    let h = TestHarness::new("rollback-broken-follows");
    let baseline = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "narHash": "sha256-nixpkgs=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "nixpkgs-rev",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs",
        "z": "z"
      }
    },
    "z": {
      "inputs": {
        "broken": ["removed_root"]
      },
      "locked": {
        "narHash": "sha256-z-old=",
        "owner": "example",
        "repo": "z",
        "rev": "z-old",
        "type": "github"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
    let current = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "narHash": "sha256-nixpkgs=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "nixpkgs-rev",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs",
        "z": "z"
      }
    },
    "z": {
      "locked": {
        "narHash": "sha256-z-new=",
        "owner": "example",
        "repo": "z",
        "rev": "z-new",
        "type": "github"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
    fs::write(h.repo_dir.join("flake.lock"), baseline).unwrap();
    h.git(&["commit", "-am", "chore: baseline with follows"]);
    fs::write(h.repo_dir.join("flake.lock"), current).unwrap();
    h.git(&["commit", "-am", "chore: current without broken follows"]);

    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["rollback", "--input", "z", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("broken follows"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(h.repo_dir.join("flake.lock")).unwrap(), pre_flake);
    assert_eq!(fs::read(h.repo_dir.join("nfu.lock")).unwrap(), pre_nfu);
}

#[test]
fn retry_rejects_missing_secondary_input_without_mutating_locks() {
    let h = TestHarness::new("missing-secondary");
    let config_path = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("secondary = \"nixpkgs-stable\"", "secondary = \"absent\"");
    fs::write(&config_path, config).unwrap();
    h.set_state("rule-rev-init:primary", "cache-miss");

    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["retry", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("absent"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(h.repo_dir.join("flake.lock")).unwrap(), pre_flake);
    assert_eq!(fs::read(h.repo_dir.join("nfu.lock")).unwrap(), pre_nfu);
    assert!(!h.repo_dir.join(".git/nfu/history.jsonl").exists());
}

#[test]
fn retry_validates_secondary_base_drv_path_even_with_separate_check_attr() {
    let h = TestHarness::new("secondary-drvpath");
    let config_path = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("include = [\"qutebrowser\"]", "include = [\"editor\"]");
    fs::write(
        &config_path,
        format!("{config}\n[packages.policy.editor]\ncheck_attr = \"check\"\n"),
    )
    .unwrap();
    h.set_state("rule-check-primary", "cache-miss");
    h.set_state("fail-secondary-editor-drv", "1");

    // 1. Secondary fails {base}.drvPath evaluation even though `check` succeeds -> exit 1, locks untouched.
    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out_fail = h.run_nfu(&["retry", "--json"]);
    assert_eq!(out_fail.status.code(), Some(1));
    assert_eq!(fs::read(h.repo_dir.join("flake.lock")).unwrap(), pre_flake);
    assert_eq!(fs::read(h.repo_dir.join("nfu.lock")).unwrap(), pre_nfu);
    assert!(!h.repo_dir.join(".git/nfu/history.jsonl").exists());

    // 2. Secondary exposes valid {base}.drvPath without `version` -> succeeds with version = "".
    h.clear_state("fail-secondary-editor-drv");
    h.set_state("fail-editor-version", "1");
    let out_ok = h.run_nfu(&["retry", "--json"]);
    assert!(
        out_ok.status.success(),
        "retry failed: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out_ok.stdout).unwrap();
    assert_eq!(report["promoted"], true);
    assert_eq!(
        report["activeOverrides"]["editor"]["input"],
        "nixpkgs-stable"
    );
    let history_raw = fs::read_to_string(h.repo_dir.join(".git/nfu/history.jsonl")).unwrap();
    let record: serde_json::Value = serde_json::from_str(history_raw.trim()).unwrap();
    assert_eq!(record["packages"]["editor"]["source"], "input");
    assert!(record["packages"]["editor"]["locked"].is_object());
    assert!(record["packages"]["editor"].get("version").is_none());
}

fn open_pty_pair() -> (File, OwnedFd) {
    // SAFETY: `posix_openpt`, `grantpt`, `unlockpt`, `ptsname`, and `open` are
    // standard POSIX PTY calls; we check every return code before wrapping the
    // resulting raw file descriptors in RAII `File` / `OwnedFd` handles.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0, "posix_openpt failed");
        let master_file = File::from_raw_fd(master);
        assert_eq!(libc::grantpt(master_file.as_raw_fd()), 0, "grantpt failed");
        assert_eq!(
            libc::unlockpt(master_file.as_raw_fd()),
            0,
            "unlockpt failed"
        );
        let name_ptr = libc::ptsname(master_file.as_raw_fd());
        assert!(!name_ptr.is_null(), "ptsname returned null");
        let slave = libc::open(name_ptr, libc::O_RDWR | libc::O_NOCTTY);
        assert!(slave >= 0, "open slave PTY failed");
        assert_eq!(libc::isatty(slave), 1, "slave fd must be a tty");
        (master_file, OwnedFd::from_raw_fd(slave))
    }
}

fn spawn_with_pty(mut command: Command) -> (std::process::Child, thread::JoinHandle<Vec<u8>>) {
    let (mut master, slave) = open_pty_pair();
    let slave_in = slave.try_clone().unwrap();
    let slave_out = slave.try_clone().unwrap();
    command
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave));
    let child = command.spawn().expect("spawn in PTY");
    drop(command);
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match master.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(err) if err.raw_os_error() == Some(libc::EIO) => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => panic!("PTY master read error: {err}"),
            }
        }
        buf
    });
    (child, reader)
}

fn run_in_pty(command: Command) -> (ExitStatus, Vec<u8>) {
    let (mut child, reader) = spawn_with_pty(command);
    let status = child.wait().expect("wait PTY child");
    let output = reader.join().expect("join PTY reader");
    (status, output)
}

#[test]
fn verbose_retry_classifies_warnings_and_errors_identically_on_pipe_and_pty() {
    for (label, script, expected_class, expected_snippet) in [
        (
            "warning-exit-0",
            "echo 'warning: unable to download from simulated cache' >&2\nexit 0\n",
            "Classification: NetworkInconclusive",
            "warning: unable to download from simulated cache",
        ),
        (
            "error-exit-1",
            "echo 'error: builder failed' >&2\nexit 1\n",
            "Classification: EvalOrBuildFailure",
            "error: builder failed",
        ),
    ] {
        let h = TestHarness::new(&format!("tee-{label}"));
        let builder = h.bin_dir.join("custom-build");
        fs::write(&builder, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)).unwrap();

        let toml_path = h.repo_dir.join("nfu.toml");
        let toml = fs::read_to_string(&toml_path).unwrap();
        fs::write(
            &toml_path,
            format!(
                "build_command = [\"{}\", \"{{target}}\"]\n{toml}",
                builder.display()
            ),
        )
        .unwrap();
        let locked_override = "{\n  \"overrides\": {\n    \"qutebrowser\": {\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\",\n      \"source\": \"input\"\n    }\n  },\n  \"version\": 1\n}\n";
        fs::write(h.repo_dir.join("nfu.lock"), locked_override).unwrap();
        h.git(&[
            "commit",
            "-am",
            "chore: configure custom build command and active override",
        ]);

        // 1. Pipe execution
        let pipe_out = h.run_nfu(&["retry", "-v"]);
        assert_eq!(pipe_out.status.code(), Some(1), "pipe {label}");
        assert_eq!(h.read_nfu_lock(), locked_override, "pipe {label} lock");
        let pipe_log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
        assert!(
            pipe_log.contains(expected_class),
            "pipe {label}: {pipe_log}"
        );
        assert!(
            pipe_log.contains(expected_snippet),
            "pipe {label}: {pipe_log}"
        );

        // 2. Interactive PTY execution (`stderr.is_terminal() == true`)
        fs::remove_file(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
        let (pty_status, pty_bytes) = run_in_pty(h.nfu_command(&["retry", "-v"]));
        assert_eq!(pty_status.code(), Some(1), "pty {label}");
        assert_eq!(h.read_nfu_lock(), locked_override, "pty {label} lock");
        let pty_log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
        assert!(pty_log.contains(expected_class), "pty {label}: {pty_log}");
        assert!(pty_log.contains(expected_snippet), "pty {label}: {pty_log}");
        let pty_text = String::from_utf8_lossy(&pty_bytes);
        assert!(
            pty_text.contains(expected_snippet),
            "pty stream {label}: {pty_text}"
        );
    }
}

#[test]
fn verbose_tee_interrupt_cleans_descendants_and_worktree_on_pipe_and_pty() {
    for use_pty in [false, true] {
        for signal in ["-INT", "-TERM"] {
            let h = TestHarness::new(&format!("tee-int-{use_pty}-{signal}"));
            let marker = h.state_dir.join("descendant-marker");
            let builder = h.bin_dir.join("slow-build");
            fs::write(
                &builder,
                format!(
                    "#!/bin/sh\nsleep 60 &\ndesc=$!\nprintf '%s\\n%s\\n' \"$desc\" \"$PWD\" > \"{}\"\nwait\n",
                    marker.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)).unwrap();

            let toml_path = h.repo_dir.join("nfu.toml");
            let toml = fs::read_to_string(&toml_path).unwrap();
            fs::write(
                &toml_path,
                format!(
                    "build_command = [\"{}\", \"{{target}}\"]\n{toml}",
                    builder.display()
                ),
            )
            .unwrap();
            h.git(&["commit", "-am", "chore: configure slow build command"]);
            let pre_nfu = h.read_nfu_lock();

            let (mut child, pty_reader) = if use_pty {
                let (c, r) = spawn_with_pty(h.nfu_command(&["retry", "-v"]));
                (c, Some(r))
            } else {
                let mut cmd = h.nfu_command(&["retry", "-v"]);
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                (cmd.spawn().unwrap(), None)
            };

            let start = Instant::now();
            let (desc_pid, worktree) = loop {
                if let Ok(raw) = fs::read_to_string(&marker) {
                    let mut lines = raw.lines();
                    if let (Some(pid_str), Some(wt_str)) = (lines.next(), lines.next())
                        && !pid_str.trim().is_empty()
                        && !wt_str.trim().is_empty()
                    {
                        break (pid_str.trim().to_owned(), PathBuf::from(wt_str.trim()));
                    }
                }
                if start.elapsed() > Duration::from_secs(10) || child.try_wait().unwrap().is_some()
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("slow-build marker was not written (pty={use_pty}, sig={signal})");
                }
                thread::sleep(Duration::from_millis(10));
            };

            assert!(
                Command::new("kill")
                    .args([signal, &child.id().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );

            let start = Instant::now();
            while child.try_wait().unwrap().is_none() {
                if start.elapsed() > Duration::from_secs(5) {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("nfu did not exit after {signal} (pty={use_pty})");
                }
                thread::sleep(Duration::from_millis(10));
            }
            let output = child.wait_with_output().unwrap();
            let stream_text = if let Some(reader) = pty_reader {
                String::from_utf8_lossy(&reader.join().unwrap()).into_owned()
            } else {
                String::from_utf8_lossy(&output.stderr).into_owned()
            };
            assert!(!output.status.success());
            assert!(
                stream_text.contains("interrupt"),
                "pty={use_pty} sig={signal}: {stream_text}"
            );
            assert!(
                !worktree.parent().unwrap().exists(),
                "worktree still exists: {}",
                worktree.display()
            );
            assert!(
                !h.git(&["worktree", "list", "--porcelain"])
                    .contains("nfu-worktree-")
            );
            assert_eq!(h.read_nfu_lock(), pre_nfu);

            // Confirm background descendant in the private process group was terminated.
            let alive = Command::new("kill")
                .args(["-0", &desc_pid])
                .output()
                .unwrap();
            assert!(
                !alive.status.success(),
                "descendant {desc_pid} survived {signal}"
            );
        }
    }

    // Also verify >128 KiB interleaved stdout + stderr succeeds under live `nfu retry -v`.
    let h = TestHarness::new("tee-large-interleaved");
    let builder = h.bin_dir.join("flood-build");
    fs::write(
        &builder,
        "#!/bin/sh\no='oooo'; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"\ne='eeee'; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"\ni=0\nwhile [ \"$i\" -lt 140 ]; do printf '%s' \"$o\"; printf '%s' \"$e\" >&2; i=$((i + 1)); done\n",
    )
    .unwrap();
    fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)).unwrap();
    let toml_path = h.repo_dir.join("nfu.toml");
    let toml = fs::read_to_string(&toml_path).unwrap();
    fs::write(
        &toml_path,
        format!(
            "build_command = [\"{}\", \"{{target}}\"]\n{toml}",
            builder.display()
        ),
    )
    .unwrap();
    let out = h.run_nfu(&["retry", "-v"]);
    assert!(
        out.status.success(),
        "large tee retry -v failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rollback_handles_mm_index_state_without_modifying_index() {
    let h = TestHarness::new("rollback-mm");
    let rev1 = make_flake_lock("rev-1", "sha256-1=", "other-1");
    let rev2 = make_flake_lock("rev-2", "sha256-2=", "other-2");
    let rev3 = make_flake_lock("rev-3", "sha256-3=", "other-3");

    fs::write(h.repo_dir.join("flake.lock"), &rev1).unwrap();
    h.git(&["commit", "-am", "chore: lock rev 1"]);
    fs::write(h.repo_dir.join("flake.lock"), &rev2).unwrap();
    h.git(&["commit", "-am", "chore: lock rev 2"]);

    // Enter MM state: HEAD = rev2, index = rev3, disk = rev2.
    fs::write(h.repo_dir.join("flake.lock"), &rev3).unwrap();
    h.git(&["add", "flake.lock"]);
    fs::write(h.repo_dir.join("flake.lock"), &rev2).unwrap();
    assert!(
        h.git(&["status", "--short", "flake.lock"])
            .starts_with("MM ")
    );

    // 1. MM alone: selects HEAD (rev2), keeps disk at rev2 and index at rev3, returns noop.
    let out_noop = h.run_nfu(&["rollback", "--json"]);
    assert!(
        out_noop.status.success(),
        "{}",
        String::from_utf8_lossy(&out_noop.stderr)
    );
    let report_noop: serde_json::Value = serde_json::from_slice(&out_noop.stdout).unwrap();
    assert_eq!(report_noop["mode"], "noop");
    assert_eq!(h.read_flake_lock(), rev2);
    assert_eq!(h.git(&["show", ":flake.lock"]), rev3);

    // 2. MM on flake.lock + unstaged edit on nfu.lock -> restores nfu.lock to HEAD, keeps index at rev3.
    let head_nfu = h.read_nfu_lock();
    fs::write(
        h.repo_dir.join("nfu.lock"),
        "{\"overrides\":{},\"version\":1}\n",
    )
    .unwrap();
    let out_uncommitted = h.run_nfu(&["rollback", "--json"]);
    assert!(out_uncommitted.status.success());
    let report_uncommitted: serde_json::Value =
        serde_json::from_slice(&out_uncommitted.stdout).unwrap();
    assert_eq!(report_uncommitted["mode"], "uncommitted");
    assert_eq!(h.read_nfu_lock(), head_nfu);
    assert_eq!(h.read_flake_lock(), rev2);
    assert_eq!(h.git(&["show", ":flake.lock"]), rev3);

    // 3. Clean HEAD == index == disk -> previous-lock (rev1).
    h.git(&["checkout", "HEAD", "--", "flake.lock"]);
    assert!(h.git(&["status", "--short"]).trim().is_empty());
    let out_prev = h.run_nfu(&["rollback", "--json"]);
    assert!(out_prev.status.success());
    let report_prev: serde_json::Value = serde_json::from_slice(&out_prev.stdout).unwrap();
    assert_eq!(report_prev["mode"], "previous-lock");
    assert_eq!(h.read_flake_lock(), rev1);
}

#[test]
fn rollback_all_removes_recreated_flake_lock_when_nfu_write_fails() {
    struct RestoreDirMode(PathBuf);
    impl Drop for RestoreDirMode {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let h = TestHarness::new("rollback-absent-flake-lock");
    let locks_dir = h.repo_dir.join("locks");
    let locks_file = locks_dir.join("nfu.lock");
    fs::create_dir_all(&locks_dir).unwrap();
    fs::write(
        &locks_file,
        "{\n  \"overrides\": {},\n  \"version\": 1\n}\n",
    )
    .unwrap();
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let config_path = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        config.replace("lock_file = \"nfu.lock\"", "lock_file = \"locks/nfu.lock\""),
    )
    .unwrap();
    h.git(&["add", "-A"]);
    h.git(&["commit", "-m", "chore: move nfu lock under locks/"]);

    // Delete flake.lock and dirty locks/nfu.lock while locks/ is read-only -> rollback --all
    // recreates flake.lock, fails writing locks/nfu.lock, and must unlink recreated flake.lock!
    fs::remove_file(h.repo_dir.join("flake.lock")).unwrap();
    fs::write(
        &locks_file,
        "{\n  \"overrides\": {\n    \"qutebrowser\": {\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\",\n      \"source\": \"input\"\n    }\n  },\n  \"version\": 1\n}\n",
    )
    .unwrap();
    let _restore_guard = RestoreDirMode(locks_dir.clone());
    fs::set_permissions(&locks_dir, fs::Permissions::from_mode(0o555)).unwrap();

    let out = h.run_nfu(&["rollback", "--all"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        !h.repo_dir.join("flake.lock").exists(),
        "recreated flake.lock must be removed when second write fails"
    );
}

#[test]
fn retry_repairs_history_jsonl_missing_trailing_newline() {
    let h = TestHarness::new("history-no-trailing-nl");
    let seed = h.run_nfu(&["retry"]);
    assert!(seed.status.success());

    let history_path = h.repo_dir.join(".git/nfu/history.jsonl");
    let raw = fs::read_to_string(&history_path).unwrap();
    let without_nl = raw.trim_end_matches('\n');
    fs::write(&history_path, without_nl).unwrap();

    // 1. status succeeds on 1-line history lacking trailing newline.
    let status1 = h.run_nfu(&["status", "--json"]);
    assert!(
        status1.status.success(),
        "status1 failed: {}",
        String::from_utf8_lossy(&status1.stderr)
    );

    // 2. retry succeeds and repairs the newline boundary instead of writing `}{`.
    let retry = h.run_nfu(&["retry", "--json"]);
    assert!(
        retry.status.success(),
        "retry failed: {}",
        String::from_utf8_lossy(&retry.stderr)
    );

    // 3. Fresh status exits 0 and reads cleanly; file has 2 valid JSON lines.
    let status2 = h.run_nfu(&["status", "--json"]);
    assert!(
        status2.status.success(),
        "status2 failed after append: {}",
        String::from_utf8_lossy(&status2.stderr)
    );
    let final_raw = fs::read_to_string(&history_path).unwrap();
    assert!(!final_raw.contains("}{"), "{final_raw}");
    assert_eq!(final_raw.lines().count(), 2, "{final_raw}");
}

#[test]
fn retry_readonly_history_fails_before_mutating_locks() {
    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o644));
        }
    }

    let h = TestHarness::new("readonly-history");
    let override_lock = "{\n  \"overrides\": {\n    \"qutebrowser\": {\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\",\n      \"source\": \"input\"\n    }\n  },\n  \"version\": 1\n}\n";
    fs::write(h.repo_dir.join("nfu.lock"), override_lock).unwrap();
    h.git(&["commit", "-am", "chore: seed removable override"]);

    let nfu_dir = h.repo_dir.join(".git/nfu");
    fs::create_dir_all(&nfu_dir).unwrap();
    let history_path = nfu_dir.join("history.jsonl");
    fs::write(&history_path, b"").unwrap();
    let _restore = RestoreMode(history_path.clone());
    fs::set_permissions(&history_path, fs::Permissions::from_mode(0o444)).unwrap();

    let out = h.run_nfu(&["retry", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        h.read_nfu_lock(),
        override_lock,
        "nfu.lock must stay unchanged when history prepare fails"
    );
    assert!(fs::read(&history_path).unwrap().is_empty());
}

#[test]
fn custom_pkgs_attr_preflight_uses_is_attrs_without_hello() {
    let h = TestHarness::new("custom-pkgs-attr");
    let config_path = h.repo_dir.join("nfu.toml");

    // 1. Minimal flake-attr target with pkgs_attr = "tools", include = ["editor"], no hello -> succeeds!
    fs::write(
        &config_path,
        r#"version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"

[targets.custom]
type = "flake-attr"
attr = "probe"
pkgs_attr = "tools"
checks = false

[fallback]
enable = true
order = ["primary"]

[packages]
mode = "explicit"
include = ["editor"]
"#,
    )
    .unwrap();
    let out_ok = h.run_nfu(&["retry", "--json"]);
    assert!(
        out_ok.status.success(),
        "custom pkgs_attr retry failed: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );

    // 2. pkgs_attr = "absentRoot" -> exits 1 naming absentRoot.
    let ok_cfg = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        ok_cfg.replace("pkgs_attr = \"tools\"", "pkgs_attr = \"absentRoot\""),
    )
    .unwrap();
    let out_absent = h.run_nfu(&["retry", "--json"]);
    assert_eq!(out_absent.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_absent.stderr).contains("absentRoot"),
        "{}",
        String::from_utf8_lossy(&out_absent.stderr)
    );

    // 3. pkgs_attr = "scalarRoot" -> exits 1 naming scalarRoot.
    fs::write(
        &config_path,
        ok_cfg.replace("pkgs_attr = \"tools\"", "pkgs_attr = \"scalarRoot\""),
    )
    .unwrap();
    let out_scalar = h.run_nfu(&["retry", "--json"]);
    assert_eq!(out_scalar.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_scalar.stderr).contains("scalarRoot"),
        "{}",
        String::from_utf8_lossy(&out_scalar.stderr)
    );

    // 4. Valid `tools` missing `editor` -> passes preflight and fails during package resolution.
    fs::write(&config_path, &ok_cfg).unwrap();
    h.set_state("missing-editor-in-tools", "1");
    let out_missing_pkg = h.run_nfu(&["retry", "--json"]);
    assert_eq!(out_missing_pkg.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_missing_pkg.stderr).contains("editor"),
        "{}",
        String::from_utf8_lossy(&out_missing_pkg.stderr)
    );
    h.clear_state("missing-editor-in-tools");

    // 5. NixOS target with module syntax error -> fails preflight with syntax error.
    fs::write(
        &config_path,
        r#"version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"

[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"

[packages]
mode = "explicit"
include = ["qutebrowser"]
"#,
    )
    .unwrap();
    h.set_state("fail-local-module", "1");
    let out_syntax = h.run_nfu(&["retry", "--json"]);
    assert_eq!(out_syntax.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_syntax.stderr).contains("syntax error"),
        "{}",
        String::from_utf8_lossy(&out_syntax.stderr)
    );
}

#[test]
fn plan_and_update_agree_on_nfu_lock_changed_when_lock_absent_or_migrating() {
    // 1. Absent nfu.lock + fallback.enable = false + unchanged flake.lock -> plan and update agree (`nfuLockChanged = true`).
    let h = TestHarness::new("plan-update-absent-lock");
    // Seed history so initial bootstrap doesn't mask update behavior.
    assert!(h.run_nfu(&["retry"]).status.success());

    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    h.git(&["rm", "nfu.lock"]);
    let cfg_path = h.repo_dir.join("nfu.toml");
    let orig_cfg = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        orig_cfg.replace("[fallback]\nenable = true", "[fallback]\nenable = false"),
    )
    .unwrap();
    h.git(&[
        "commit",
        "-am",
        "chore: remove nfu.lock and disable fallback",
    ]);

    let plan_out = h.run_nfu(&["plan", "--input", "nixpkgs", "--json"]);
    assert!(
        plan_out.status.success(),
        "{}",
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan_json: serde_json::Value = serde_json::from_slice(&plan_out.stdout).unwrap();
    assert_eq!(plan_json["flakeLockChanged"], false);
    assert_eq!(plan_json["nfuLockChanged"], true);
    assert!(!h.repo_dir.join("nfu.lock").exists());

    let upd_out = h.run_nfu(&["update", "--input", "nixpkgs", "--json"]);
    assert!(
        upd_out.status.success(),
        "{}",
        String::from_utf8_lossy(&upd_out.stderr)
    );
    let upd_json: serde_json::Value = serde_json::from_slice(&upd_out.stdout).unwrap();
    assert_eq!(upd_json["flakeLockChanged"], plan_json["flakeLockChanged"]);
    assert_eq!(upd_json["nfuLockChanged"], plan_json["nfuLockChanged"]);
    assert!(h.repo_dir.join("nfu.lock").exists());

    // 2. Existing valid empty nfu.lock + unchanged flake.lock -> both report false.
    let plan2 = h.run_nfu(&["plan", "--input", "nixpkgs", "--json"]);
    assert!(plan2.status.success());
    let plan2_json: serde_json::Value = serde_json::from_slice(&plan2.stdout).unwrap();
    let upd2 = h.run_nfu(&["update", "--input", "nixpkgs", "--json"]);
    assert!(upd2.status.success());
    let upd2_json: serde_json::Value = serde_json::from_slice(&upd2.stdout).unwrap();
    assert_eq!(plan2_json["flakeLockChanged"], false);
    assert_eq!(plan2_json["nfuLockChanged"], false);
    assert_eq!(plan2_json["nfuLockChanged"], upd2_json["nfuLockChanged"]);

    // 3. Multi-target config with legacy global override in nfu.lock and identical effective overrides -> both report true.
    let global_override_lock = "{\n  \"overrides\": {\n    \"qutebrowser\": {\n      \"source\": \"input\",\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\"\n    }\n  },\n  \"version\": 1\n}\n";
    fs::write(h.repo_dir.join("nfu.lock"), global_override_lock).unwrap();
    fs::write(
        &cfg_path,
        format!(
            "{}\n[targets.server]\ntype = \"nixos\"\nattr = \"nixosConfigurations.server\"\nchecks = false\n",
            orig_cfg.replace(
                "[fallback]\nenable = true",
                "[fallback]\nenable = true\norder = [\"primary\", \"secondary\"]",
            )
        ),
    )
    .unwrap();
    h.git(&["add", "nfu.toml", "nfu.lock"]);
    h.git(&[
        "commit",
        "-m",
        "chore: multi-target with legacy global override",
    ]);
    h.set_state("rule-rev-init:primary", "cache-miss");

    let plan_multi = h.run_nfu(&["plan", "--target", "lambda", "--json"]);
    assert!(
        plan_multi.status.success(),
        "{}",
        String::from_utf8_lossy(&plan_multi.stderr)
    );
    let plan_multi_json: serde_json::Value = serde_json::from_slice(&plan_multi.stdout).unwrap();
    assert_eq!(plan_multi_json["flakeLockChanged"], false);
    assert_eq!(plan_multi_json["nfuLockChanged"], true);
    assert_eq!(h.read_nfu_lock(), global_override_lock);

    let upd_multi = h.run_nfu(&["update", "--target", "lambda", "--json"]);
    assert!(
        upd_multi.status.success(),
        "{}",
        String::from_utf8_lossy(&upd_multi.stderr)
    );
    let upd_multi_json: serde_json::Value = serde_json::from_slice(&upd_multi.stdout).unwrap();
    assert_eq!(
        upd_multi_json["flakeLockChanged"],
        plan_multi_json["flakeLockChanged"]
    );
    assert_eq!(
        upd_multi_json["nfuLockChanged"],
        plan_multi_json["nfuLockChanged"]
    );
    let migrated: serde_json::Value = serde_json::from_str(&h.read_nfu_lock()).unwrap();
    assert!(
        migrated["overrides"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
    );
    assert_eq!(
        migrated["targets"]["lambda"]["overrides"]["qutebrowser"]["input"],
        "nixpkgs-stable"
    );
}

#[test]
fn retry_reports_accurate_removed_override_reasons() {
    let h = TestHarness::new("removed-override-reasons");
    let cfg_path = h.repo_dir.join("nfu.toml");
    let orig_cfg = fs::read_to_string(&cfg_path).unwrap();
    let seeded_lock = "{\n  \"overrides\": {\n    \"qutebrowser\": {\n      \"source\": \"input\",\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\"\n    }\n  },\n  \"version\": 1\n}\n";

    // 1. fallback.enable = false -> "override removed (fallback disabled)"
    fs::write(h.repo_dir.join("nfu.lock"), seeded_lock).unwrap();
    fs::write(
        &cfg_path,
        orig_cfg.replace("[fallback]\nenable = true", "[fallback]\nenable = false"),
    )
    .unwrap();
    let out_disabled = h.run_nfu(&["retry", "--json"]);
    assert!(
        out_disabled.status.success(),
        "{}",
        String::from_utf8_lossy(&out_disabled.stderr)
    );
    let json_disabled: serde_json::Value = serde_json::from_slice(&out_disabled.stdout).unwrap();
    assert_eq!(json_disabled["transitions"][0]["kind"], "removed");
    assert_eq!(json_disabled["transitions"][0]["to"], "primary");
    assert_eq!(
        json_disabled["transitions"][0]["reason"],
        "override removed (fallback disabled)"
    );

    // 2. Removed from packages.include -> "override removed (not in managed package list)"
    fs::write(h.repo_dir.join("nfu.lock"), seeded_lock).unwrap();
    fs::write(
        &cfg_path,
        orig_cfg.replace("include = [\"qutebrowser\"]", "include = []"),
    )
    .unwrap();
    let out_unmanaged = h.run_nfu(&["retry", "--json"]);
    assert!(
        out_unmanaged.status.success(),
        "{}",
        String::from_utf8_lossy(&out_unmanaged.stderr)
    );
    let json_unmanaged: serde_json::Value = serde_json::from_slice(&out_unmanaged.stdout).unwrap();
    assert_eq!(json_unmanaged["transitions"][0]["kind"], "removed");
    assert_eq!(json_unmanaged["transitions"][0]["to"], "primary");
    assert_eq!(
        json_unmanaged["transitions"][0]["reason"],
        "override removed (not in managed package list)"
    );

    // 3. Managed package passes primary probe -> "primary package passes validation again"
    fs::write(h.repo_dir.join("nfu.lock"), seeded_lock).unwrap();
    fs::write(&cfg_path, &orig_cfg).unwrap();
    let out_recovered = h.run_nfu(&["retry", "--json"]);
    assert!(
        out_recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&out_recovered.stderr)
    );
    let json_recovered: serde_json::Value = serde_json::from_slice(&out_recovered.stdout).unwrap();
    assert_eq!(json_recovered["transitions"][0]["kind"], "removed");
    assert_eq!(json_recovered["transitions"][0]["to"], "primary");
    assert_eq!(
        json_recovered["transitions"][0]["reason"],
        "primary package passes validation again"
    );
}
