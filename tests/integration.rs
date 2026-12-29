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
        let safe_name: String = name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '-'
                }
            })
            .collect();
        let root = std::env::temp_dir().join(format!(
            "nfu-inttest-{}-{}-{}",
            safe_name,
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

[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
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
  if grep -q '^  "targets": {{$' "$lock_file"; then
    lock_content=$(sed -n '/^  "overrides": {{$/,/^  }},$/p; /^    "host": {{/,/^    }}/p' "$lock_file")
  else
    lock_content=$(cat "$lock_file")
  fi
  if printf '%s\n' "$lock_content" | grep -q '"source": "input"'; then
    echo "stable"
  elif printf '%s\n' "$lock_content" | grep -q '"source": "release"'; then
    printf '%s\n' "$lock_content" | sed -n 's/.*"rev": "\([^"]*\)".*/\1/p' | head -n 1
  elif printf '%s\n' "$lock_content" | grep -q '"source": "last-known-good"'; then
    rev=$(printf '%s\n' "$lock_content" | sed -n 's/.*"rev": "\([^"]*\)".*/\1/p' | head -n 1)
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

if [ "$sub" = "--version" ]; then
  echo "nix (Nix) 2.36.1"
  exit 0
fi
printf '%s %s\n' "$sub" "$*" >> "$STATE_DIR/nix-calls"

case "$sub" in
  flake)
    sub2="${{1:-}}"
    shift || true
    case "$sub2" in
      show)
        if [ -f "$STATE_DIR/show-error" ]; then exit 1; fi
        if [ -f "$STATE_DIR/show-opaque-home" ]; then
          printf '{{"nixosConfigurations":{{"host":{{"type":"nixos-configuration"}}}},"homeConfigurations":{{"type":"unknown"}}}}\n'
          exit 0
        fi
        printf '{{"nixosConfigurations":{{"host":{{}}}},"homeConfigurations":{{"home":{{}}}}}}\n'
        exit 0
        ;;
      update)
        if [ -f "$STATE_DIR/check-update-inputs" ] && [ "$#" -gt 0 ]; then
          if [ "$1" != "--" ]; then
            echo "fake nix: expected -- separator before inputs" >&2
            exit 99
          fi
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
        if [ -f "$STATE_DIR/pause-update" ]; then
          printf '%s\n' "$PWD" > "$STATE_DIR/active-worktree"
          while [ ! -f "$STATE_DIR/resume-update" ]; do sleep 0.02; done
        fi
        if [ -f "$STATE_DIR/partial-update" ] && [ "$#" -gt 0 ]; then
          shift # --
          for inp in "$@"; do
            if [ "$inp" = "nixpkgs" ] || [ "$inp" = "dep" ]; then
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
        if [ -f "$STATE_DIR/relock" ]; then
          echo "error: updating input 'new-dep' is required; lock file changes are forbidden" >&2
          exit 1
        fi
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
    if echo "$all_args" | grep -q '\.passthru\.nfuInput'; then
      if [ -f "$STATE_DIR/ignore-overlay" ]; then echo ignored; exit 0; fi
      lock_file="nfu.lock"
      if [ -f nfu.toml ]; then
        cfg_lock=$(sed -n 's/^lock_file = "\([^"]*\)"/\1/p' nfu.toml | head -n 1)
        if [ -n "$cfg_lock" ]; then lock_file="$cfg_lock"; fi
      fi
      sed -n 's/.*"input": "\([^"]*\)".*/\1/p' "$lock_file" | head -n 1
      exit 0
    fi
    if echo "$all_args" | grep -q '\.passthru\.nfuNarHash'; then
      if [ -f "$STATE_DIR/ignore-overlay" ]; then echo ignored; exit 0; fi
      lock_file="nfu.lock"
      if [ -f nfu.toml ]; then
        cfg_lock=$(sed -n 's/^lock_file = "\([^"]*\)"/\1/p' nfu.toml | head -n 1)
        if [ -n "$cfg_lock" ]; then lock_file="$cfg_lock"; fi
      fi
      sed -n 's/.*"narHash": "\([^"]*\)".*/\1/p' "$lock_file" | head -n 1
      exit 0
    fi
    if echo "$all_args" | grep -q ".#homeConfigurations" && echo "$all_args" | grep -q "builtins.attrNames"; then
      printf '["user@generic","user@host"]\n'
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
    if echo "$all_args" | grep -Eq '(qutebrowser|firefox)\.version'; then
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
        echo "error: syntax error, unexpected '}}', at hosts/host/default.nix:12:1" >&2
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
    if echo "$all_args" | grep -Eq 'nixosConfigurations\.(host|other|laptop)\.pkgs'; then
      rev="$(cur_rev)"
      allow_local="false"
      if echo "$all_args" | grep -q '"qutebrowser" = {{ allowLocalBuild = true;'; then
        allow_local="true"
      fi
      if echo "$all_args" | grep -q '"editor"'; then
        printf '[{{"attr":"editor","checkAttr":"check","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/55555555555555555555555555555555-check-%s.drv","version":"1.0.0"}}]\n' "$rev"
      elif echo "$all_args" | grep -q '"firefox"'; then
        allow_local="false"
        if echo "$all_args" | grep -q '"firefox" = {{ allowLocalBuild = true;'; then
          allow_local="true"
        fi
        printf '[{{"attr":"firefox","checkAttr":"firefox","allowLocalBuild":%s,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-firefox-%s.drv","version":"1.0"}}]\n' "$allow_local" "$rev"
      elif echo "$all_args" | grep -q '"hello"'; then
        printf '[{{"attr":"hello","checkAttr":"hello","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/00000000000000000000000000000000-hello-%s.drv","version":"2.12.1"}},{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":%s,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}]\n' "$rev" "$allow_local" "$rev"
      else
        printf '[{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":%s,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}]\n' "$allow_local" "$rev"
      fi
      exit 0
    fi
    if echo "$all_args" | grep -q "nixosConfigurations.host" && echo "$all_args" | grep -q "mkTagOverlay"; then
      rev="$(cur_rev)"
      if [ -f packages.txt ] && grep -q "fclones" packages.txt; then
        printf '{{"packages":[{{"attr":"fclones","checkAttr":"fclones","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/44444444444444444444444444444444-fclones-%s.drv","version":"0.35.0"}},{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}],"incomplete":false}}\n' "$rev" "$rev"
      else
        printf '{{"packages":[{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}],"incomplete":false}}\n' "$rev"
      fi
      exit 0
    fi
    ;;
  config)
    sub2="${{1:-}}"
    key="${{2:-}}"
    if [ "$sub2" = "show" ] && [ "$key" = "--json" ]; then
      read_flag effective-nix-config '{{"system":{{"value":"fixture"}}}}'
      exit 0
    fi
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
      if [ ! -f "$STATE_DIR/allow-bbbb" ] && echo "$*" | grep -q 'bbbbbbbbbbbb'; then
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
    if echo "$all_args" | grep -q '\.default-missing'; then
      echo "error: flake does not provide attribute default-missing" >&2
      exit 1
    fi
    if echo "$all_args" | grep -q -- "--dry-run"; then
      if echo "$all_args" | grep -q '\.pkgs\.'; then
        printf '%s %s\n' "$src" "$all_args" >> "$STATE_DIR/probed-packages"
      fi
      if [ "$src" = "stable" ] && [ -f "$STATE_DIR/secondary-network-error" ]; then
        echo "error: unable to download stable cache data: Couldn't resolve host name" >&2
        exit 1
      fi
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
      elif echo "$all_args" | grep -Eq "qutebrowser|firefox"; then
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
        if [ -f "$STATE_DIR/require-binary-only" ] && echo "$all_args" | grep -q '\.pkgs\.firefox'; then
          printf '[{{"drvPath":"/nix/store/11111111111111111111111111111111-firefox.drv","outputs":{{"out":"/nix/store/33333333333333333333333333333333-firefox-binary"}}}}]\n'
        fi
        exit 0
      fi
    else
      module_package=false
      if echo "$all_args" | grep -Eq '\.pkgs\.|/nix/store/33333333333333333333333333333333-firefox-binary'; then
        module_package=true
        printf '%s %s\n' "$src" "$all_args" >> "$STATE_DIR/realized-packages"
        if [ -f "$STATE_DIR/require-history-absent-on-package-build" ] && [ -s "$STATE_DIR/../repo/.git/nfu/history.jsonl" ]; then
          echo "error: approval was written before package realization" >&2
          exit 96
        fi
        if [ -f "$STATE_DIR/require-binary-only" ]; then
          case "$all_args" in
            *"--max-jobs 0"*"builders  "*"/nix/store/33333333333333333333333333333333-firefox-binary"*) ;;
            *)
              touch "$STATE_DIR/source-builder-ran"
              exit 97
              ;;
          esac
          echo "error: substitute retrieval failed" >&2
          exit 1
        fi
        if [ -f "$STATE_DIR/fail-explicit-build" ]; then
          echo "error: editor realization failed" >&2
          exit 1
        fi
      else
        cp flake.lock "$STATE_DIR/built-flake.lock"
        lock_file=$(sed -n 's/^lock_file = "\([^"]*\)"/\1/p' nfu.toml | head -n 1)
        cp "${{lock_file:-nfu.lock}}" "$STATE_DIR/built-nfu.lock"
        if [ -f "$STATE_DIR/block-build" ]; then
          printf '%s\n' "$PWD" > "$STATE_DIR/active-worktree"
          while [ ! -f "$STATE_DIR/resume-build" ]; do sleep 0.02; done
        fi
      fi
      if [ -f "$STATE_DIR/otp-test" ]; then
        echo "error: Cannot build '/nix/store/abc-python3.14-pykeepass-4.2.0.drv'." >&2
        echo "       > FAILED tests/test_otp.py::test_decode_secret" >&2
        echo "       > E ValueError: OTP secret must be at least 80 bits after decoding" >&2
        echo "error: Cannot build '/nix/store/def-qutebrowser-3.7.0.drv'." >&2
        echo "error: Cannot build '/nix/store/xyz-nixos-system-host.drv'." >&2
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
        [ "$(cat tracked.nix)" = "edited-tracked" ] || exit 57
        [ ! -e local.nix ] && ! git ls-files --error-unmatch -- local.nix >/dev/null 2>&1 || exit 58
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
      if [ "$module_package" = "true" ] && [ -f "$STATE_DIR/fail-target-only" ]; then
        rule="ok"
      fi
      if [ "$rule" = "network" ]; then
        echo "checking substituter for $rule_key"
        echo "error: unable to download narinfo: Couldn't resolve host name (6)" >&2
        echo "build ended without a cache result" >&2
        exit 1
      elif [ "$rule" = "fail" ]; then
        echo "error: build failed for $rule_key" >&2
        exit 1
      fi
      while [ "$#" -gt 0 ]; do
        if [ "$1" = "--out-link" ]; then
          shift
          ln -sfn /nix/store/55555555555555555555555555555555-fixture "$1"
        fi
        shift
      done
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
        let nix_store = self.bin_dir.join("nix-store");
        fs::write(
            &nix_store,
            format!(
                "#!/bin/sh\nset -eu\n[ \"$1\" = --realise ] && [ \"$3\" = --add-root ] && [ \"$5\" = --indirect ]\nif [ -f '{}/require-history-absent-on-output-link' ] && [ -s '{}/.git/nfu/history.jsonl' ]; then exit 94; fi\nln -sfn \"$2\" \"$4\"\nprintf '%s\\n' \"$4\"\n",
                self.state_dir.display(),
                self.repo_dir.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(nix_store, fs::Permissions::from_mode(0o755)).unwrap();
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
        let mut command = self.command(env!("CARGO_BIN_EXE_nfu"));
        command.args(args);
        command
    }

    fn command(&self, bin: &str) -> Command {
        let old_path = std::env::var("PATH").unwrap_or_default();
        let new_path = format!("{}:{}", self.bin_dir.display(), old_path);
        let mut command = Command::new(bin);
        command.current_dir(&self.repo_dir).env("PATH", new_path);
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
fn stable_build_preserves_previous_primary_approval() {
    let h = TestHarness::new("lifecycle");
    let initial_head = h.git(&["rev-parse", "HEAD"]).trim().to_string();
    // Create a result symlink in repo root to verify --no-link preserves it.
    let result_link = h.repo_dir.join("result");
    symlink("/nix/store/original-result-target", &result_link).unwrap();

    // Attempt A: prepare and validate the candidate on primary.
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
    assert!(!history_path(&h).exists());
    success(h.run_nfu(&["build", "--json"]));
    let primary = history_records(&h);
    assert_eq!(primary.len(), 1);
    assert_eq!(primary[0]["packages"]["qutebrowser"]["source"], "primary");
    assert_eq!(primary[0]["packages"]["qutebrowser"]["rev"], "rev-A");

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
    success(h.run_nfu(&["build", "--json"]));
    let recorded = history_records(&h);
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0], primary[0]);
    assert_eq!(recorded[1]["packages"]["qutebrowser"]["source"], "input");
    assert_eq!(
        recorded[1]["packages"]["qutebrowser"]["input"],
        "nixpkgs-stable"
    );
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
        if rev != "C" {
            success(h.run_nfu(&["build", "--json"]));
        }
        let lock: serde_json::Value = serde_json::from_str(&h.read_nfu_lock()).unwrap();
        if rev == "B" {
            assert_eq!(lock["overrides"]["qutebrowser"]["input"], "release");
        } else if rev == "C" {
            assert_eq!(lock["overrides"]["qutebrowser"]["input"], "rolling");
        }
    }
}

#[test]
fn update_locked_reselects_without_refresh() {
    let h = TestHarness::new("unchanged-lock");
    let head_before = h.git(&["rev-parse", "HEAD"]);
    h.set_next_flake_lock("rev-B", "sha256-hash-B=", "other-B");
    h.set_state("rule-rev-B:primary", "cache-miss");
    let out1 = h.run_nfu(&["update"]);
    assert!(out1.status.success());
    assert!(h.read_nfu_lock().contains("nixpkgs-stable"));

    let before = h.read_flake_lock();
    h.clear_state("nix-calls");
    h.clear_state("rule-rev-B:primary");
    let out2 = h.run_nfu(&["update", "--locked"]);
    assert!(
        out2.status.success(),
        "update with unchanged lock failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), head_before);
    assert_eq!(h.read_flake_lock(), before);
    assert!(
        !nix_calls(&h)
            .iter()
            .any(|call| call.starts_with("flake update"))
    );
}

#[test]
fn preview_preserves_checkout_and_reports_fallback() {
    let h = TestHarness::new("plan");
    let head_before = h.git(&["rev-parse", "HEAD"]);
    h.set_next_flake_lock("rev-P", "sha256-hash-P=", "other-P");
    h.set_state("rule-rev-P:primary", "cache-miss");

    let out = h.run_nfu(&["update", "--dry-run", "-v"]);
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
fn update_locked_handles_external_lock_and_preserves_working_tree_on_failure() {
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

    let out = h.run_nfu(&["update", "--locked"]);
    assert!(
        !out.status.success(),
        "retry should fail when all origins fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("qutebrowser"), "{stderr}");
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
    let out2 = h.run_nfu(&["update", "--locked"]);
    assert!(
        out2.status.success(),
        "retry should succeed once stable works: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(h.read_nfu_lock().contains("\"input\": \"nixpkgs-stable\""));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), head_before);
    assert!(!history_path(&h).exists());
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
    h.set_next_flake_lock("rev-N", "sha256-hash-N=", "other-N");
    h.set_state("rule-rev-N:primary", "cache-miss");
    h.set_state("build-rev-N:primary", "network");
    let config_path = h.repo_dir.join("nfu.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[packages.policy.qutebrowser]\nallow_local_build = true\n");
    fs::write(config_path, config).unwrap();

    success(h.run_nfu(&["update"]));
    let before = h.read_flake_lock();
    let out = h.run_nfu(&["build", "-v"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stderr.to_lowercase().contains("network") || stderr.contains("Couldn't resolve host"),
        "{stderr}"
    );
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
            .nfu_command(&["update", "--dry-run", "--json"])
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
fn rollback_input_restores_shared_pins_and_discards_preview_offline() {
    let h = TestHarness::new("rollback-shared");
    rewrite_config(&h, |cfg| {
        cfg + "\n[targets.other]\ntype = \"nixos\"\nattr = \"nixosConfigurations.other\"\n"
    });
    let pin = include_str!("fixtures/lock-v1/valid/release-target.json");
    fs::write(h.repo_dir.join("nfu.lock"), pin).unwrap();
    h.git(&["commit", "-am", "test: pin release"]);
    fs::write(
        h.repo_dir.join("nfu.lock"),
        r#"{"version":1,"overrides":{}}"#,
    )
    .unwrap();
    fs::write(
        h.repo_dir.join("flake.lock"),
        make_flake_lock("rev-init", "sha256-init=", "other-new"),
    )
    .unwrap();
    let preview = h.repo_dir.join(".git/nfu/preview.json");
    fs::create_dir_all(preview.parent().unwrap()).unwrap();
    fs::write(&preview, "expired").unwrap();
    success(h.run_nfu(&["rollback", "--input", "other"]));
    assert_eq!(h.read_nfu_lock(), pin);
    assert!(!preview.exists());
    assert!(nix_calls(&h).is_empty());
}

#[test]
fn rollback_handles_uncommitted_and_committed_locks_without_committing() {
    let h = TestHarness::new("rollback");
    let head0 = h.git(&["rev-parse", "HEAD"]).trim().to_string();

    // Seed initial primary approval so subsequent update can resolve last-known-good.
    success(h.run_nfu(&["build"]));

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
    // A last-known-good pin requires restoring nfu.lock even for an unrelated TOML input.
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
    assert!(!h.read_nfu_lock().contains("last-known-good"));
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
    assert!(!h.read_nfu_lock().contains("last-known-good"));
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
    assert!(toml.contains("[targets.\"host\"]"));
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

[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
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
    let out_plan = h.run_nfu(&["update", "--dry-run"]);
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

[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
checks = true

[packages]
mode = "explicit"
include = []
"#,
    )
    .unwrap();
    h.git(&["add", "nfu.toml"]);
    h.git(&["commit", "-m", "chore: empty explicit list"]);

    let out_empty = h.run_nfu(&["update", "--dry-run"]);
    assert!(out_empty.status.success());
    assert!(String::from_utf8_lossy(&out_empty.stdout).contains("empty include list"));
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

    // Seed initial primary approval so update can fall back to last-known-good.
    success(h.run_nfu(&["build"]));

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
    assert_eq!(report["phase"], "prepared");
    assert!(report.get("committedSha").is_none());
    assert!(report.get("validatedRefUpdated").is_none());
    assert!(
        report["activeOverrides"]["fclones"].is_object(),
        "expected fclones discovered from uncommitted edit, got: {report}"
    );
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-W\""));
    assert!(h.read_nfu_lock().contains("\"fclones\""));
    // Preparation preserves HEAD, the staged file and the absent ledger.
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head_after_base);
    assert!(!h.has_any_nfu_ref());
    assert!(!history_path(&h).exists());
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
fn update_reports_pending_build_validation() {
    let h = TestHarness::new("plan-local-build-stable");
    let config_path = h.repo_dir.join("nfu.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config = config.replace("qutebrowser", "firefox");
    config.push_str("\n[packages.policy.firefox]\nallow_local_build = true\n");
    fs::write(&config_path, config).unwrap();
    h.git(&["add", "nfu.toml"]);
    h.git(&["commit", "-m", "chore: allow local build for firefox"]);

    // 1. Primary cache miss with allow_local_build = true plans local build on primary with notice.
    h.set_next_flake_lock("rev-LB", "sha256-hash-LB=", "other-LB");
    h.set_state("rule-rev-LB:primary", "cache-miss");

    let out = h.run_nfu(&["update", "--dry-run", "--json"]);
    assert!(
        out.status.success(),
        "update --dry-run --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid preview JSON");
    assert!(
        report["activeOverrides"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
    );
    assert_eq!(report["plannedLocalBuilds"], serde_json::json!(["firefox"]));
    write_stable_override(&h, "firefox");
    let pending = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(
        pending["plannedLocalBuilds"],
        serde_json::json!(["firefox"])
    );
    let why = removal_reason(&pending, "firefox");
    assert!(
        why.to_lowercase().contains("pending build validation"),
        "{why}"
    );

    write_stable_override(&h, "firefox");
    h.clear_state("rule-rev-LB:primary");
    let recovered = json_success(h.run_nfu(&["update", "--locked", "--json"]));
    assert_eq!(recovered["plannedLocalBuilds"], serde_json::json!([]));
    let why = removal_reason(&recovered, "firefox");
    assert!(why.to_lowercase().contains("probe"), "{why}");

    // 2. Secondary cache miss rejects local build even when allow_local_build = true.
    h.set_state("rule-rev-LB:primary", "eval-fail");
    h.set_state("rule-rev-LB:stable", "cache-miss");
    let out_sec = h.run_nfu(&["update", "--dry-run", "--json"]);
    assert!(!out_sec.status.success());
    let stderr = String::from_utf8_lossy(&out_sec.stderr);
    assert!(stderr.contains("requires local build"), "{stderr}");
}

#[test]
fn preview_isolates_single_broken_package_during_batched_dry_run() {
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

    let out = h.run_nfu(&["update", "--dry-run", "--json"]);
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
fn preview_replaces_tracked_links_without_touching_their_referents() {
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
    let out = h.run_nfu(&["update", "--dry-run", "--json"]);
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
        let out = h.run_nfu(&["build", "--json"]);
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
    assert!(String::from_utf8_lossy(&out.stderr).contains("host"));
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
    let out = h.run_nfu(&["update", "--dry-run", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(external).unwrap(), contents);
}

#[test]
fn cli_lists_new_workflow_and_rejects_old_commands() {
    let h = TestHarness::new("cli-help");
    for (args, hint) in [
        (vec![], "Environment:"),
        (vec!["-h"], "FLAKE"),
        (vec!["--help"], "-v, --verbose"),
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

    let long_help = success(h.run_nfu(&["--help"]));
    assert!(!long_help.contains("Exit codes"), "{long_help}");
    assert!(
        long_help
            .lines()
            .any(|line| line.trim_start().starts_with("build "))
    );
    for command in ["plan", "retry"] {
        let out = h.run_nfu(&[command]);
        assert_eq!(out.status.code(), Some(2), "{command}");
        assert!(out.stdout.is_empty());
    }
    for removed in [
        vec!["update", "--no-commit"],
        vec!["build", "--no-commit"],
        vec!["status", "--bogus"],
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
    let out = h.run_nfu(&["update", "--dry-run", "--input", "a"]);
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
fn preview_and_update_reject_flag_like_and_nonexistent_inputs() {
    let h = TestHarness::new("input-validation");
    for arg in ["", "   "] {
        let out = h.run_nfu(&[
            "init",
            "--force",
            "--attr",
            "packages.host",
            "--target",
            arg,
        ]);
        assert_eq!(out.status.code(), Some(2));
    }
    assert!(nix_calls(&h).is_empty());
    h.set_state("check-update-inputs", "1");

    for args in [
        vec!["update", "--dry-run", "--input=--version"],
        vec!["update", "--dry-run", "--input", ""],
        vec!["update", "--input=--help"],
        vec!["update", "--input", "   "],
    ] {
        let out = h.run_nfu(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("invalid input name"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let out = h.run_nfu(&["update", "--dry-run", "--input", "nonexistent-foo"]);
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
        "user@host",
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
    assert_eq!(report["target"], "user@host");
    assert_eq!(report["type"], "home-manager");
    assert_eq!(report["attr"], "homeConfigurations.\"user@host\"");
    assert_eq!(report["baselineValidated"], false);
    assert!(report["discoveryWarning"].is_null());

    for (mask, mode) in [("022", 0o644), ("077", 0o600)] {
        for file in ["nfu.toml", "nfu.lock"] {
            fs::remove_file(h.repo_dir.join(file)).unwrap();
        }
        let mut command = h.command("sh");
        command.args([
            "-c",
            r#"umask "$1" && exec "$2" init --target user@host --mode explicit"#,
            "sh",
            mask,
            env!("CARGO_BIN_EXE_nfu"),
        ]);
        success(command.output().unwrap());
        for file in ["nfu.toml", "nfu.lock"] {
            let actual = fs::metadata(h.repo_dir.join(file))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(actual & 0o777, mode, "{file} under umask {mask}");
        }
    }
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
    let failed = h.run_nfu(&["update", "--dry-run"]);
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
    let preview = h.run_nfu(&["update", "--dry-run", "-v"]);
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
    let limits = "--option connect-timeout 15 --option stalled-download-timeout 60";
    assert!(queries.lines().all(|line| line.contains(limits)));
    let calls = nix_calls(&h);
    assert!(
        calls
            .iter()
            .any(|line| line.starts_with("flake metadata") && line.contains(limits))
    );
    assert!(calls.iter().all(|line| !line.contains(limits)
        || line.starts_with("flake metadata")
        || line.starts_with("path-info")));
    assert!(queries.lines().next().unwrap().contains("bbbbbbbbbbbb"));
    let update = h.run_nfu(&["update"]);
    assert!(
        update.status.success(),
        "{}",
        String::from_utf8_lossy(&update.stderr)
    );
    success(h.run_nfu(&["build", "--json"]));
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
    success(h.run_nfu(&["build", "--json"]));
    let baseline = (h.read_flake_lock(), h.read_nfu_lock());
    let ledger = h.repo_dir.join(".git/nfu/history.jsonl");
    let before = fs::read(&ledger).unwrap();
    h.set_state("otp-test", "1");
    let result = h.run_nfu(&["build"]);
    assert!(!result.status.success());
    let summary = String::from_utf8_lossy(&result.stderr);
    for term in [
        "test_decode_secret",
        "80 bits after decoding",
        "python3.14-pykeepass",
        "qutebrowser",
        "system-host",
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
fn release_build_records_history_without_committing_or_creating_refs() {
    let h = archive_fixture();
    let before = h.git(&["rev-parse", "HEAD"]);
    let result = h.run_nfu(&["update"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(h.read_nfu_lock().contains("release"));
    assert!(!history_path(&h).exists());
    success(h.run_nfu(&["build", "--json"]));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), before);
    assert!(!h.has_any_nfu_ref());
    assert!(h.repo_dir.join(".git/nfu/history.jsonl").exists());
}

#[test]
fn build_mirrors_git_flake_source() {
    let h = TestHarness::new("index-mirror");
    fs::write(h.repo_dir.join("local.nix"), "\"keep\"\n").unwrap();
    fs::write(h.repo_dir.join("old.nix"), "moved").unwrap();
    fs::write(h.repo_dir.join("tracked.nix"), "original").unwrap();
    h.git(&["add", "local.nix", "old.nix", "tracked.nix"]);
    h.git(&["commit", "-m", "test: track flake sources"]);

    // 1. `git rm --cached local.nix` while local.nix stays on disk (`D ` / `??`).
    h.git(&["rm", "--cached", "local.nix"]);
    assert!(h.repo_dir.join("local.nix").exists());
    h.set_state("require-local-nix", "1");

    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out_fail = h.run_nfu(&["build", "--json"]);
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
    fs::write(h.repo_dir.join("tracked.nix"), "edited-tracked").unwrap();
    h.set_state("inspect-index-states", "1");

    let out_ok = h.run_nfu(&["build", "--json"]);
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

    let out = h.run_nfu(&["build", "--json"]);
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
        vec!["update", "--dry-run", "--json"],
        vec!["update", "--json"],
        vec!["build", "--json"],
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
fn update_locked_rejects_missing_secondary_input_without_mutating_locks() {
    let h = TestHarness::new("missing-secondary");
    let config_path = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("secondary = \"nixpkgs-stable\"", "secondary = \"absent\"");
    fs::write(&config_path, config).unwrap();
    h.set_state("rule-rev-init:primary", "cache-miss");

    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["update", "--locked", "--json"]);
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
fn update_locked_validates_secondary_base_drv_path_even_with_separate_check_attr() {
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
    let out_fail = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out_fail.status.code(), Some(1));
    assert_eq!(fs::read(h.repo_dir.join("flake.lock")).unwrap(), pre_flake);
    assert_eq!(fs::read(h.repo_dir.join("nfu.lock")).unwrap(), pre_nfu);
    assert!(!h.repo_dir.join(".git/nfu/history.jsonl").exists());

    // 2. Secondary exposes valid {base}.drvPath without `version` -> succeeds with version = "".
    h.clear_state("fail-secondary-editor-drv");
    h.set_state("fail-editor-version", "1");
    let out_ok = h.run_nfu(&["update", "--locked", "--json"]);
    assert!(
        out_ok.status.success(),
        "locked update failed: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out_ok.stdout).unwrap();
    assert_eq!(report["phase"], "prepared");
    assert_eq!(
        report["activeOverrides"]["editor"]["input"],
        "nixpkgs-stable"
    );
    h.clear_state("rule-check-primary");
    success(h.run_nfu(&["build", "--json"]));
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
fn verbose_build_classifies_warnings_and_errors_identically_on_pipe_and_pty() {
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
        let pipe_out = h.run_nfu(&["build", "-v"]);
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
        let (pty_status, pty_bytes) = run_in_pty(h.nfu_command(&["build", "-v"]));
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
                let (c, r) = spawn_with_pty(h.nfu_command(&["build", "-v"]));
                (c, Some(r))
            } else {
                let mut cmd = h.nfu_command(&["build", "-v"]);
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

    // Also verify >128 KiB interleaved stdout + stderr succeeds under live `nfu build -v`.
    let h = TestHarness::new("tee-large-interleaved");
    let builder = h.bin_dir.join("flood-build");
    fs::write(
        &builder,
        "#!/bin/sh\no='oooo'; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"\ne='eeee'; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"\ni=0\nwhile [ \"$i\" -lt 140 ]; do printf '%s' \"$o\"; printf '%s' \"$e\" >&2; i=$((i + 1)); done\nexec nix build \"$@\"\n",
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
    let out = h.run_nfu(&["build", "-v"]);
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
fn build_repairs_history_jsonl_missing_trailing_newline() {
    let h = TestHarness::new("history-no-trailing-nl");
    let seed = h.run_nfu(&["build"]);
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
    let retry = h.run_nfu(&["build", "--json"]);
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
fn build_readonly_history_fails_before_mutating_locks() {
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

    let out = h.run_nfu(&["build", "--json"]);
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
    let out_ok = h.run_nfu(&["update", "--locked", "--json"]);
    assert!(
        out_ok.status.success(),
        "custom pkgs_attr locked update failed: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );

    // 2. pkgs_attr = "absentRoot" -> exits 1 naming absentRoot.
    let ok_cfg = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        ok_cfg.replace("pkgs_attr = \"tools\"", "pkgs_attr = \"absentRoot\""),
    )
    .unwrap();
    let out_absent = h.run_nfu(&["update", "--locked", "--json"]);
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
    let out_scalar = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out_scalar.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_scalar.stderr).contains("scalarRoot"),
        "{}",
        String::from_utf8_lossy(&out_scalar.stderr)
    );

    // 4. Valid `tools` missing `editor` -> passes preflight and fails during package resolution.
    fs::write(&config_path, &ok_cfg).unwrap();
    h.set_state("missing-editor-in-tools", "1");
    let out_missing_pkg = h.run_nfu(&["update", "--locked", "--json"]);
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

[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"

[packages]
mode = "explicit"
include = ["qutebrowser"]
"#,
    )
    .unwrap();
    h.set_state("fail-local-module", "1");
    let out_syntax = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out_syntax.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_syntax.stderr).contains("syntax error"),
        "{}",
        String::from_utf8_lossy(&out_syntax.stderr)
    );
}

#[test]
fn preview_and_update_agree_on_nfu_lock_changed_when_lock_absent_or_migrating() {
    // 1. Absent nfu.lock + fallback.enable = false + unchanged flake.lock -> plan and update agree (`nfuLockChanged = true`).
    let h = TestHarness::new("plan-update-absent-lock");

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

    let plan_out = h.run_nfu(&["update", "--dry-run", "--input", "nixpkgs", "--json"]);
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
    let plan2 = h.run_nfu(&["update", "--dry-run", "--input", "nixpkgs", "--json"]);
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

    let plan_multi = h.run_nfu(&["update", "--dry-run", "--target", "host", "--json"]);
    assert!(
        plan_multi.status.success(),
        "{}",
        String::from_utf8_lossy(&plan_multi.stderr)
    );
    let plan_multi_json: serde_json::Value = serde_json::from_slice(&plan_multi.stdout).unwrap();
    assert_eq!(plan_multi_json["flakeLockChanged"], false);
    assert_eq!(plan_multi_json["nfuLockChanged"], true);
    assert_eq!(h.read_nfu_lock(), global_override_lock);

    let upd_multi = h.run_nfu(&["update", "--target", "host", "--json"]);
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
        migrated["targets"]["host"]["overrides"]["qutebrowser"]["input"],
        "nixpkgs-stable"
    );
}

#[test]
fn update_locked_reports_accurate_removed_override_reasons() {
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
    let out_disabled = h.run_nfu(&["update", "--locked", "--json"]);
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
    let out_unmanaged = h.run_nfu(&["update", "--locked", "--json"]);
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

    // 3. Managed package passes the primary cache probe.
    fs::write(h.repo_dir.join("nfu.lock"), seeded_lock).unwrap();
    fs::write(&cfg_path, &orig_cfg).unwrap();
    let out_recovered = h.run_nfu(&["update", "--locked", "--json"]);
    assert!(
        out_recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&out_recovered.stderr)
    );
    let json_recovered: serde_json::Value = serde_json::from_slice(&out_recovered.stdout).unwrap();
    assert_eq!(json_recovered["transitions"][0]["kind"], "removed");
    assert_eq!(json_recovered["transitions"][0]["to"], "primary");
    assert!(
        removal_reason(&json_recovered, "qutebrowser")
            .to_lowercase()
            .contains("probe")
    );
}

const FIXTURE_OUT_PATH: &str = "/nix/store/55555555555555555555555555555555-fixture";
const SYSTEM_INSTALLABLE: &str = ".#nixosConfigurations.host.config.system.build.toplevel";

fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn failure(out: Output, code: i32) -> String {
    assert_eq!(
        out.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    String::from_utf8(out.stderr).unwrap()
}

fn json_success(out: Output) -> serde_json::Value {
    let stdout = success(out);
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}\n{stdout}"))
}

fn history_path(h: &TestHarness) -> PathBuf {
    h.repo_dir.join(".git/nfu/history.jsonl")
}

fn history_records(h: &TestHarness) -> Vec<serde_json::Value> {
    fs::read_to_string(history_path(h))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn nix_calls(h: &TestHarness) -> Vec<String> {
    fs::read_to_string(h.state_dir.join("nix-calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn target_realizations(calls: &[String], installable: &str) -> usize {
    calls
        .iter()
        .filter(|line| {
            line.starts_with("build ") && line.contains(installable) && !line.contains("--dry-run")
        })
        .count()
}

fn rewrite_config(h: &TestHarness, edit: impl FnOnce(String) -> String) {
    let path = h.repo_dir.join("nfu.toml");
    let updated = edit(fs::read_to_string(&path).unwrap());
    fs::write(path, updated).unwrap();
}

fn stable_override_bytes(attr: &str) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "version": 1,
        "overrides": {
            (attr): {
                "source": "input",
                "input": "nixpkgs-stable",
                "reason": "cache-miss",
            },
        },
    }))
    .unwrap()
}

fn write_stable_override(h: &TestHarness, attr: &str) {
    fs::write(h.repo_dir.join("nfu.lock"), stable_override_bytes(attr)).unwrap();
}

fn removal_reason<'a>(report: &'a serde_json::Value, package: &str) -> &'a str {
    report["transitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|change| change["package"] == package && change["kind"] == "removed")
        .unwrap_or_else(|| panic!("missing removal of {package}: {report}"))["reason"]
        .as_str()
        .unwrap()
}

#[test]
fn update_prepares_selected_input_without_realizing() {
    let h = TestHarness::new("prepare-selected-input");
    let mut lock: serde_json::Value = serde_json::from_str(&h.read_flake_lock()).unwrap();
    let inputs = lock["nodes"]["root"]["inputs"].as_object_mut().unwrap();
    let primary = inputs.remove("nixpkgs").unwrap();
    inputs.insert("dep".into(), primary);
    fs::write(
        h.repo_dir.join("flake.lock"),
        serde_json::to_string_pretty(&lock).unwrap(),
    )
    .unwrap();
    rewrite_config(&h, |cfg| {
        cfg.replace("primary = \"nixpkgs\"", "primary = \"dep\"")
    });
    h.git(&["commit", "-am", "test: set input aliases"]);
    h.set_state("partial-update", "1");
    h.set_state("check-update-inputs", "1");

    let report = json_success(h.run_nfu(&["update", "--input", "dep", "--json"]));
    assert_eq!(report["phase"], "prepared");
    let prepared: serde_json::Value = serde_json::from_str(&h.read_flake_lock()).unwrap();
    assert_eq!(prepared["nodes"]["nixpkgs_3"]["locked"]["rev"], "rev-1");
    assert_eq!(prepared["nodes"]["root"]["inputs"]["dep"], "nixpkgs_3");
    assert_eq!(
        prepared["nodes"]["root"]["inputs"]["other"],
        lock["nodes"]["root"]["inputs"]["other"]
    );
    assert_eq!(prepared["nodes"]["other"], lock["nodes"]["other"]);
    assert_eq!(
        prepared["nodes"]["child_other"],
        lock["nodes"]["child_other"]
    );
    let calls = nix_calls(&h);
    assert!(
        calls.iter().any(|call| call == "flake update -- dep"),
        "{calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("build ") && !call.contains("--dry-run"))
            .count(),
        0,
        "preparation must not realize packages or the target: {calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("flake check"))
            .count(),
        0,
        "preparation must not run flake checks: {calls:?}"
    );
    assert!(
        calls.iter().all(|call| !call.starts_with("flake check")
            && (!call.starts_with("build ") || call.contains("--dry-run"))),
        "{calls:?}"
    );
    assert!(!history_path(&h).exists());
}

#[test]
fn update_prepares_stable_override_in_configured_lock() {
    let h = TestHarness::new("prepare-stable-scoped");
    let relocated = h.repo_dir.join("locks/nfu.lock");
    fs::create_dir_all(relocated.parent().unwrap()).unwrap();
    let existing = serde_json::json!({
        "version": 1,
        "overrides": {},
        "targets": {"laptop": {"overrides": {"foo": {
            "source": "input", "input": "nixpkgs-stable", "reason": "cache-miss"
        }}}},
    });
    fs::write(&relocated, serde_json::to_string_pretty(&existing).unwrap()).unwrap();
    let default_lock = h.read_nfu_lock();
    rewrite_config(&h, |cfg| {
        cfg.replace("lock_file = \"nfu.lock\"", "lock_file = \"locks/nfu.lock\"")
            .replace("qutebrowser", "firefox")
            + "\n[targets.laptop]\ntype = \"nixos\"\nattr = \"nixosConfigurations.laptop\"\n"
    });
    h.git(&["add", "nfu.toml", "locks/nfu.lock"]);
    h.set_next_flake_lock("rev-firefox", "sha256-firefox=", "other-init");
    h.set_state("rule-rev-firefox:primary", "cache-miss");

    let report = json_success(h.run_nfu(&["update", "--target", "host", "--json"]));
    let lock: serde_json::Value = serde_json::from_slice(&fs::read(&relocated).unwrap()).unwrap();
    let firefox = &lock["targets"]["host"]["overrides"]["firefox"];
    assert_eq!(firefox["source"], "input");
    assert_eq!(firefox["input"], "nixpkgs-stable");
    assert_eq!(report["activeOverrides"]["firefox"], *firefox);
    assert_eq!(lock["targets"]["laptop"], existing["targets"]["laptop"]);
    assert_eq!(lock["overrides"], serde_json::json!({}));
    assert_eq!(h.read_nfu_lock(), default_lock);
}

#[test]
fn update_preserves_history_bytes() {
    let h = TestHarness::new("prepare-history");
    success(h.run_nfu(&["update"]));
    assert!(!history_path(&h).exists());

    success(h.run_nfu(&["build"]));
    let old = fs::read_to_string(history_path(&h)).unwrap();
    let original = old.trim_end_matches('\n').as_bytes();
    fs::write(history_path(&h), original).unwrap();
    h.set_next_flake_lock("rev-history", "sha256-history=", "other-history");
    success(h.run_nfu(&["update"]));
    assert!(h.read_flake_lock().contains("rev-history"));
    assert_eq!(fs::read(history_path(&h)).unwrap(), original);
}

fn verify_concurrent_base_changes(stage: &str, pause_flag: &str) {
    for changed in ["HEAD", "flake.lock", "nfu.lock"] {
        let h = TestHarness::new(&format!("{stage}-race-{changed}"));
        h.set_next_flake_lock("rev-prepared", "sha256-prepared=", "other-prepared");
        h.set_state(pause_flag, "1");
        let mut child = h
            .nfu_command(&[stage, "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let marker = h.state_dir.join("active-worktree");
        let started = Instant::now();
        while !marker.is_file() {
            if started.elapsed() > Duration::from_secs(10) || child.try_wait().unwrap().is_some() {
                h.set_state(&format!("resume-{stage}"), "1");
                let _ = child.kill();
                let out = child.wait_with_output().unwrap();
                panic!(
                    "no {stage} worktree at hook: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        if changed == "HEAD" {
            h.git(&[
                "commit",
                "--allow-empty",
                "-m",
                "test: advance HEAD during operation",
            ]);
        } else {
            let path = h.repo_dir.join(changed);
            let mut external = fs::read_to_string(&path).unwrap();
            external.push_str("\n  \n");
            fs::write(path, external).unwrap();
        }
        let expected = (
            h.git(&["rev-parse", "HEAD"]),
            h.read_flake_lock(),
            h.read_nfu_lock(),
        );
        h.set_state(&format!("resume-{stage}"), "1");
        let stderr = failure(child.wait_with_output().unwrap(), 1);
        assert!(
            stderr.contains(changed) && stderr.contains("concurrent"),
            "{stderr}"
        );
        assert_eq!(
            expected,
            (
                h.git(&["rev-parse", "HEAD"]),
                h.read_flake_lock(),
                h.read_nfu_lock()
            )
        );
        assert!(!history_path(&h).exists());
    }
}

#[test]
fn update_rejects_concurrent_base_changes() {
    verify_concurrent_base_changes("update", "pause-update");
}

#[test]
fn build_rejects_concurrent_base_changes() {
    verify_concurrent_base_changes("build", "block-build");
}

#[test]
fn build_validates_exact_committed_pair() {
    let h = TestHarness::new("build-committed-pair");
    let flake = format!(
        "\n{}",
        make_flake_lock("rev-external", "sha256-external=", "other-external")
    );
    let overrides = format!("{}\n  ", stable_override_bytes("qutebrowser"));
    fs::write(h.repo_dir.join("flake.lock"), &flake).unwrap();
    fs::write(h.repo_dir.join("nfu.lock"), &overrides).unwrap();
    rewrite_config(&h, |cfg| {
        cfg.replace("checks = true", "checks = false")
            .replace("secondary = \"nixpkgs-stable\"\n", "")
            .replace(
                "enable = true",
                "enable = true\norder = [\"primary\", \"cache:https://cache.nixos.org\"]",
            )
    });
    h.git(&["commit", "-am", "test: commit externally prepared pins"]);
    h.set_state("rule-rev-external:primary", "cache-miss");
    fs::write(
        h.bin_dir.join("curl"),
        format!(
            "#!/bin/sh\ntouch '{}/unexpected-archive'\nexit 1\n",
            h.state_dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(h.bin_dir.join("curl"), fs::Permissions::from_mode(0o755)).unwrap();

    let fresh = h.root.join("fresh");
    h.git(&["clone", "-q", ".", fresh.to_str().unwrap()]);
    let out = h
        .nfu_command(&["build", "--target", "host", "--json"])
        .current_dir(&fresh)
        .output()
        .unwrap();
    let report = json_success(out);
    assert_eq!(report["target"], "host");
    assert_eq!(
        fs::read_to_string(h.state_dir.join("built-flake.lock")).unwrap(),
        flake
    );
    assert_eq!(
        fs::read_to_string(h.state_dir.join("built-nfu.lock")).unwrap(),
        overrides
    );
    assert_eq!(fs::read_to_string(fresh.join("flake.lock")).unwrap(), flake);
    assert_eq!(
        fs::read_to_string(fresh.join("nfu.lock")).unwrap(),
        overrides
    );
    let calls = nix_calls(&h);
    assert_eq!(
        target_realizations(&calls, SYSTEM_INSTALLABLE),
        1,
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .all(|call| !call.starts_with("flake update") && !call.starts_with("flake check")),
        "{calls:?}"
    );
    assert!(!h.state_dir.join("unexpected-archive").exists());
    let probes = fs::read_to_string(h.state_dir.join("probed-packages")).unwrap();
    assert!(
        probes.lines().all(|line| line.starts_with("stable ")),
        "{probes}"
    );
    assert!(
        fs::read_to_string(h.state_dir.join("realized-packages"))
            .unwrap()
            .lines()
            .any(|line| line.starts_with("stable ") && line.contains(".pkgs.qutebrowser")),
        "{calls:?}"
    );
    let receipt: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fresh.join(".git/nfu/history.jsonl")).unwrap())
            .unwrap();
    assert_eq!(
        receipt["packages"]["qutebrowser"]["input"],
        "nixpkgs-stable"
    );
}

#[test]
fn build_rejects_missing_invalid_or_stale_locks() {
    for name in ["flake.lock", "nfu.lock"] {
        for invalid in [None, Some("{broken JSON"), Some("{}")] {
            let h = TestHarness::new("build-bad-lock");
            let path = h.repo_dir.join(name);
            let other = h.repo_dir.join(if name == "flake.lock" {
                "nfu.lock"
            } else {
                "flake.lock"
            });
            let untouched = fs::read(&other).unwrap();
            if let Some(invalid) = invalid {
                fs::write(&path, invalid).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            let stderr = failure(h.run_nfu(&["build", "--json"]), 1);
            assert!(
                stderr.contains(name) && stderr.contains("nfu update"),
                "{stderr}"
            );
            assert_eq!(fs::read(&other).unwrap(), untouched);
            assert_eq!(
                fs::read(&path).ok(),
                invalid.map(|bytes| bytes.as_bytes().to_vec())
            );
            assert!(!history_path(&h).exists());
        }
    }
    let h = TestHarness::new("build-relock");
    h.set_state("relock", "1");
    let stderr = failure(h.run_nfu(&["build", "--json"]), 1);
    assert!(
        stderr.contains("new-dep") && stderr.contains("nfu update"),
        "{stderr}"
    );
    assert!(!history_path(&h).exists());
}

#[test]
fn build_enforces_binary_only_selections() {
    let h = TestHarness::new("build-binary-firefox");
    rewrite_config(&h, |cfg| cfg.replace("qutebrowser", "firefox"));
    write_stable_override(&h, "firefox");
    let before = (h.read_flake_lock(), h.read_nfu_lock());

    h.set_state("rule-rev-init:stable", "cache-miss");
    let miss = failure(h.run_nfu(&["build", "--json"]), 1);
    assert!(miss.contains("firefox"), "{miss}");
    assert!(
        miss.contains("cache miss")
            || miss.contains("requires local build")
            || miss.contains("would"),
        "{miss}"
    );
    assert_eq!(target_realizations(&nix_calls(&h), SYSTEM_INSTALLABLE), 0);
    assert!(!h.state_dir.join("realized-packages").exists());

    h.clear_state("rule-rev-init:stable");
    h.clear_state("nix-calls");
    h.set_state("require-binary-only", "1");
    let failed = failure(h.run_nfu(&["build", "--json"]), 1);
    assert!(
        failed.contains("firefox") && failed.contains("substitute retrieval failed"),
        "{failed}"
    );
    assert!(!h.state_dir.join("source-builder-ran").exists());
    let attempts = fs::read_to_string(h.state_dir.join("realized-packages")).unwrap();
    assert_eq!(attempts.lines().count(), 1, "{attempts}");
    assert!(
        attempts.contains("/nix/store/33333333333333333333333333333333-firefox-binary"),
        "{attempts}"
    );
    assert!(!attempts.contains(".pkgs.firefox"), "{attempts}");
    assert_eq!(target_realizations(&nix_calls(&h), SYSTEM_INSTALLABLE), 0);
    assert!(!history_path(&h).exists());
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), before);
}

#[test]
fn build_realizes_explicit_package_and_check() {
    let h = TestHarness::new("build-explicit-editor");
    rewrite_config(&h, |cfg| {
        cfg.replace("qutebrowser", "editor")
            + "\n[packages.policy.editor]\ncheck_attr = \"check\"\n"
    });
    h.set_state("require-history-absent-on-package-build", "1");
    json_success(h.run_nfu(&["build", "--json"]));
    let calls = nix_calls(&h);
    let target = calls
        .iter()
        .position(|line| {
            line.starts_with("build ")
                && line.contains(SYSTEM_INSTALLABLE)
                && !line.contains("--dry-run")
        })
        .unwrap();
    for installable in [
        ".#nixosConfigurations.host.pkgs.editor",
        ".#nixosConfigurations.host.pkgs.check",
    ] {
        assert!(
            calls[..target].iter().any(|line| line.starts_with("build ")
                && line.split_whitespace().any(|arg| arg == installable)
                && !line.contains("--dry-run")),
            "missing realization of {installable}: {calls:?}"
        );
    }
    let history = history_records(&h);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["packages"]["editor"]["source"], "primary");
}

#[test]
fn build_logs_failed_steps_and_can_retry() {
    for (flag, state, cause, step) in [
        (
            "fail-check-rev",
            "rev-init",
            "flake check failed on rev-init",
            "flake check",
        ),
        (
            "fail-explicit-build",
            "1",
            "editor realization failed",
            "editor",
        ),
        (
            "build-rev-init:primary",
            "fail",
            "build failed for rev-init:primary",
            SYSTEM_INSTALLABLE,
        ),
    ] {
        let h = TestHarness::new(flag);
        rewrite_config(&h, |cfg| cfg.replace("qutebrowser", "editor"));
        let before = (h.read_flake_lock(), h.read_nfu_lock());
        h.set_state(flag, state);
        if flag == "build-rev-init:primary" {
            h.set_state("fail-target-only", "1");
        }
        failure(h.run_nfu(&["build", "--json"]), 1);
        let log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
        assert!(log.contains(cause) && log.contains(step), "{log}");
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), before);
        assert!(!history_path(&h).exists());
        h.clear_state(flag);
        h.clear_state("nix-calls");

        json_success(h.run_nfu(&["build", "--json"]));
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), before);
        assert_eq!(
            fs::read_to_string(h.state_dir.join("built-flake.lock")).unwrap(),
            before.0
        );
        assert_eq!(
            fs::read_to_string(h.state_dir.join("built-nfu.lock")).unwrap(),
            before.1
        );
        assert_eq!(history_records(&h).len(), 1);
        assert!(
            nix_calls(&h)
                .iter()
                .all(|line| !line.starts_with("flake update"))
        );
        assert!(!h.repo_dir.join(".git/nfu/last-failure.log").exists());
    }
}

#[test]
fn build_receipt_matches_exact_pair_and_installable() {
    let h = TestHarness::new("build-receipt");
    h.set_next_flake_lock("rev-receipt", "sha256-receipt=", "other-receipt");
    let preview = json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
    let prepared = json_success(h.run_nfu(&["update", "--json"]));
    for (report, phase, reused) in [(&preview, "preview", false), (&prepared, "prepared", true)] {
        assert_eq!(report.as_object().unwrap().len(), 11);
        assert_eq!(report["action"], "update");
        assert_eq!(report["phase"], phase);
        assert_eq!(report["target"], "host");
        assert_eq!(report["inputDiffs"].as_array().unwrap().len(), 2);
        assert_eq!(report["transitions"], serde_json::json!([]));
        assert_eq!(report["activeOverrides"], serde_json::json!({}));
        assert_eq!(report["flakeLockChanged"], true);
        assert!(report["nfuLockChanged"].is_boolean());
        assert_eq!(report["plannedLocalBuilds"], serde_json::json!([]));
        assert_eq!(report["previewReused"], reused);
        assert!(
            report["notes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|note| note.is_string())
        );
    }

    h.set_state("require-history-absent-on-output-link", "1");
    let build = json_success(h.run_nfu(&["build", "--out-link", "result", "--json"]));
    let result_link = h.repo_dir.join("result");
    assert_eq!(
        build,
        serde_json::json!({
            "action":"build",
            "phase":"validated",
            "target":"host",
            "outPaths":[FIXTURE_OUT_PATH],
            "outLinks":[result_link],
        })
    );
    assert_eq!(
        fs::read_link(result_link).unwrap(),
        PathBuf::from(FIXTURE_OUT_PATH)
    );
    let receipts = history_records(&h);
    assert_eq!(receipts.len(), 1);
    let receipt = &receipts[0];
    assert_eq!(receipt["target"], "host");
    assert_eq!(receipt["installable"], SYSTEM_INSTALLABLE);
    let flake_hash = blake3::hash(h.read_flake_lock().as_bytes())
        .to_hex()
        .to_string();
    let nfu_hash = blake3::hash(h.read_nfu_lock().as_bytes())
        .to_hex()
        .to_string();
    assert_eq!(
        receipt["lockPair"],
        serde_json::json!({"flakeLockBlake3":flake_hash,"nfuLockBlake3":nfu_hash})
    );
}

#[test]
fn status_tracks_exact_pair_target_and_installable() {
    let h = TestHarness::new("pair-status");
    let status = || json_success(h.run_nfu(&["status", "--target", "host", "--json"]));
    assert_eq!(status()["lockPairStatus"], "pending");
    assert!(status()["lastSuccessfulBuild"].is_null());
    json_success(h.run_nfu(&["build", "--json"]));
    let validated = status();
    assert_eq!(validated["lockPairStatus"], "validated");
    let last = &validated["lastSuccessfulBuild"];
    assert!(last.as_str().is_some_and(|value| !value.is_empty()));

    for name in ["flake.lock", "nfu.lock"] {
        let path = h.repo_dir.join(name);
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{original}\n ")).unwrap();
        let pending = status();
        assert_eq!(pending["lockPairStatus"], "pending", "{name}");
        assert_eq!(pending["lastSuccessfulBuild"], *last, "{name}");
        fs::remove_file(&path).unwrap();
        assert_eq!(status()["lockPairStatus"], "missing", "{name}");
        fs::write(&path, "{invalid").unwrap();
        let stderr = failure(h.run_nfu(&["status", "--json"]), 1);
        assert!(stderr.contains(name), "{stderr}");
        fs::write(&path, original).unwrap();
        assert_eq!(status()["lockPairStatus"], "validated", "{name}");
    }
    rewrite_config(&h, |cfg| {
        cfg.replace("nixosConfigurations.host", "nixosConfigurations.other")
    });
    let pending = status();
    assert_eq!(pending["lockPairStatus"], "pending");
    assert_eq!(pending["lastSuccessfulBuild"], *last);
    json_success(h.run_nfu(&["build", "--target", "host", "--json"]));
    rewrite_config(&h, |cfg| {
        cfg.replace("nixosConfigurations.other", "nixosConfigurations.host")
    });
    assert_eq!(status()["lockPairStatus"], "validated");
    rewrite_config(&h, |cfg| {
        cfg + "\n[targets.remote]\ntype = \"nixos\"\nattr = \"nixosConfigurations.host\"\n"
    });
    let remote = json_success(h.run_nfu(&["status", "--target", "remote", "--json"]));
    assert_eq!(remote["lockPairStatus"], "pending");
    assert!(remote["lastSuccessfulBuild"].is_null());
}

#[test]
fn commands_preserve_head_and_index() {
    let h = TestHarness::new("manual-commit-index");
    fs::write(h.repo_dir.join("extra.nix"), "staged contents").unwrap();
    h.git(&["add", "extra.nix"]);
    fs::write(h.repo_dir.join("extra.nix"), "working tree contents").unwrap();
    h.set_next_flake_lock("rev-index", "sha256-index=", "other-index");
    let original = (
        h.git(&["rev-parse", "HEAD"]),
        h.git(&["ls-files", "--stage"]),
    );
    let original_index = fs::read(h.repo_dir.join(".git/index")).unwrap();
    for stage in ["update", "build", "rollback"] {
        success(h.run_nfu(&[stage, "--json"]));
        assert_eq!(h.git(&["rev-parse", "HEAD"]), original.0, "{stage}");
        assert_eq!(h.git(&["ls-files", "--stage"]), original.1, "{stage}");
        assert_eq!(
            fs::read(h.repo_dir.join(".git/index")).unwrap(),
            original_index,
            "{stage}"
        );
    }
}

#[test]
fn update_preview_is_checkout_local_and_preserves_locks() {
    let h = TestHarness::new("preview-checkout");
    let preview_path = h.repo_dir.join(".git/nfu/preview.json");
    let before = (h.read_flake_lock(), h.read_nfu_lock());
    h.set_next_flake_lock("rev-main", "sha256-main=", "other-main");
    let report = json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
    assert_eq!(report["phase"], "preview");
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), before);
    let main_preview = fs::read(&preview_path).unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&main_preview).unwrap();
    assert_eq!(stored["version"], 1);
    assert_eq!(stored["report"]["phase"], "preview");

    let linked = h.root.join("linked");
    h.git(&["worktree", "add", "-b", "linked", linked.to_str().unwrap()]);
    fs::remove_file(linked.join("flake.lock")).unwrap();
    fs::remove_file(linked.join("nfu.lock")).unwrap();
    h.set_next_flake_lock("rev-linked", "sha256-linked=", "other-linked");
    let in_linked = h
        .nfu_command(&["update", "--dry-run", "--json"])
        .current_dir(&linked)
        .output()
        .unwrap();
    assert_eq!(json_success(in_linked)["phase"], "preview");
    assert!(!linked.join("flake.lock").exists());
    assert!(!linked.join("nfu.lock").exists());
    assert_eq!(fs::read(preview_path).unwrap(), main_preview);
    let linked_preview: serde_json::Value = serde_json::from_slice(
        &fs::read(h.repo_dir.join(".git/worktrees/linked/nfu/preview.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(linked_preview["version"], 1);
    assert_eq!(linked_preview["report"]["phase"], "preview");
    assert!(
        linked_preview["flakeLock"]
            .as_str()
            .unwrap()
            .contains("rev-linked")
    );
}

#[test]
fn update_consumes_exact_preview_even_after_upstream_moves() {
    for changed in [true, false] {
        let h = TestHarness::new("preview-consume");
        let path = h.repo_dir.join(".git/nfu/preview.json");
        if changed {
            h.set_next_flake_lock("rev-planned", "sha256-planned=", "other-planned");
            h.set_state("rule-rev-planned:primary", "cache-miss");
        }
        json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        h.set_next_flake_lock("rev-newer", "sha256-newer=", "other-newer");
        h.clear_state("nix-calls");
        let prepared = json_success(h.run_nfu(&["update", "--json"]));
        assert_eq!(prepared["previewReused"], true);
        assert_eq!(prepared["phase"], "prepared");
        assert_eq!(h.read_flake_lock(), saved["flakeLock"].as_str().unwrap());
        assert_eq!(h.read_nfu_lock(), saved["nfuLock"].as_str().unwrap());
        assert!(
            h.read_flake_lock()
                .contains(if changed { "rev-planned" } else { "rev-init" })
        );
        assert_eq!(prepared["flakeLockChanged"], changed);
        assert_eq!(prepared["nfuLockChanged"], changed);
        let reused_calls = nix_calls(&h);
        assert!(
            reused_calls
                .iter()
                .all(|line| !line.starts_with("flake update")
                    && !line.starts_with("build ")
                    && !line.starts_with("eval ")
                    && !line.starts_with("path-info")),
            "{reused_calls:?}"
        );
        assert!(!path.exists());

        h.clear_state("nix-calls");
        let fresh = json_success(h.run_nfu(&["update", "--json"]));
        assert_eq!(fresh["previewReused"], false);
        assert!(h.read_flake_lock().contains("rev-newer"));
        assert!(
            nix_calls(&h)
                .iter()
                .any(|line| line.starts_with("flake update"))
        );
    }
}

#[test]
fn update_preview_explains_invalidation() {
    for (changed, label) in [
        ("target", "target"),
        ("input", "input selection"),
        ("locked", "refresh mode"),
        ("head", "HEAD"),
        ("flake.lock", "flake.lock"),
        ("nfu.lock", "override lock"),
        ("tracked", "tracked source"),
        ("staged", "tracked source"),
        ("config", "configuration"),
        ("settings", "Nix settings"),
        ("history", "history"),
        ("missing", ""),
        ("unreadable", "unreadable"),
    ] {
        let h = TestHarness::new(&format!("preview-{changed}"));
        if changed == "config" {
            // nfu reads checkout-local configuration even when Git excludes it from the flake.
            h.git(&["rm", "--cached", "nfu.toml"]);
            h.git(&["commit", "-m", "test: use checkout-local config"]);
        }
        if changed == "target" {
            rewrite_config(&h, |cfg| {
                cfg + "\n[targets.other]\ntype = \"nixos\"\nattr = \"nixosConfigurations.other\"\nchecks = false\n"
            });
            let no_target = failure(h.run_nfu(&["update", "--dry-run", "--json"]), 1);
            assert!(no_target.contains("--target"), "{no_target}");
        }
        h.set_next_flake_lock("rev-planned", "sha256-planned=", "other-planned");
        let preview =
            json_success(h.run_nfu(&["update", "--target", "host", "--dry-run", "--json"]));
        assert_eq!(preview["target"], "host");
        let mut args = vec!["update", "--json"];
        let path = h.repo_dir.join(".git/nfu/preview.json");
        match changed {
            "target" => args.extend(["--target", "other"]),
            "input" => args.extend(["--input", "other"]),
            "locked" => args.push("--locked"),
            "head" => {
                h.git(&["commit", "--allow-empty", "-m", "test: move preview HEAD"]);
            }
            "flake.lock" | "nfu.lock" => {
                let lock = h.repo_dir.join(changed);
                let old = fs::read_to_string(&lock).unwrap();
                fs::write(lock, format!("{old}\n ")).unwrap();
            }
            "tracked" => fs::write(
                h.repo_dir.join("flake.nix"),
                "{ outputs = _: {}; } # local\n",
            )
            .unwrap(),
            "staged" => {
                fs::write(h.repo_dir.join("new.nix"), "{ }").unwrap();
                h.git(&["add", "new.nix"]);
            }
            "config" => rewrite_config(&h, |cfg| cfg.replace("checks = true", "checks = false")),
            "settings" => h.set_state(
                "effective-nix-config",
                r#"{"substituters":{"value":["https://user:secret-cache@example.test"]}}"#,
            ),
            "history" => {
                success(h.run_nfu(&["build", "--json"]));
            }
            "missing" => fs::remove_file(path).unwrap(),
            "unreadable" => fs::write(path, "truncated json {").unwrap(),
            _ => unreachable!(),
        }

        h.set_next_flake_lock(
            "rev-replacement",
            "sha256-replacement=",
            "other-replacement",
        );
        h.clear_state("nix-calls");
        let fresh = json_success(h.run_nfu(&args));
        assert!(
            !h.repo_dir.join(".git/nfu/preview.json").exists(),
            "{changed}"
        );
        assert_eq!(fresh["phase"], "prepared", "{changed}: {fresh}");
        assert_eq!(fresh["previewReused"], false, "{changed}: {fresh}");
        if changed != "locked" {
            assert!(
                nix_calls(&h)
                    .iter()
                    .any(|line| line.starts_with("flake update")),
                "{changed}"
            );
            assert!(h.read_flake_lock().contains("rev-replacement"), "{changed}");
        }
        if !label.is_empty() {
            let notes = fresh["notes"].as_array().unwrap();
            if changed == "unreadable" {
                assert!(
                    notes
                        .iter()
                        .any(|note| note.as_str().unwrap().contains(label)),
                    "{changed}: {fresh}"
                );
            } else {
                let categories = notes.iter().find_map(|note| {
                    note.as_str()
                        .unwrap()
                        .strip_prefix("Saved preview invalidated: ")
                });
                assert_eq!(
                    categories,
                    Some(format!("{label}.").as_str()),
                    "{changed}: {fresh}"
                );
            }
        }
        if changed == "target" {
            assert_eq!(fresh["target"], "other");
        } else {
            assert_eq!(fresh["target"], "host");
        }
    }

    // The effective settings enter the preview identity without storing raw cache credentials.
    let h = TestHarness::new("preview-digest-redaction");
    h.set_state(
        "effective-nix-config",
        r#"{"substituters":{"value":["https://user:secret-cache@example.test"]}}"#,
    );
    json_success(h.run_nfu(&["update", "--locked", "--dry-run", "--json"]));
    let preview = fs::read_to_string(h.repo_dir.join(".git/nfu/preview.json")).unwrap();
    assert!(!preview.contains("secret-cache"), "{preview}");
}

#[test]
fn update_locked_validates_arguments_and_base() {
    let h = TestHarness::new("update-locked-arguments");
    let git = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let git = success(git);
    let git_wrapper = h.bin_dir.join("git");
    fs::write(
        &git_wrapper,
        format!(
            "#!/bin/sh\nif [ \"$1,$2\" = 'worktree,add' ]; then touch '{}/opened-worktree'; fi\nexec '{}' \"$@\"\n",
            h.state_dir.display(),
            git.trim()
        ),
    )
    .unwrap();
    fs::set_permissions(git_wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    failure(
        h.run_nfu(&["update", "--locked", "--input", "dep", "--json"]),
        2,
    );
    assert!(!h.state_dir.join("opened-worktree").exists());
    assert!(nix_calls(&h).is_empty());

    fs::remove_file(h.repo_dir.join("flake.lock")).unwrap();
    let nfu_lock = h.read_nfu_lock();
    let missing = failure(h.run_nfu(&["update", "--locked", "--json"]), 1);
    assert!(
        missing.contains("flake.lock") && missing.contains("nfu update"),
        "{missing}"
    );
    assert!(!h.repo_dir.join("flake.lock").exists());
    assert_eq!(h.read_nfu_lock(), nfu_lock);
}

#[test]
fn update_verbose_reports_decisions_and_timings() {
    let mut observed = Vec::new();
    for args in [["-v", "update"], ["update", "-v"]] {
        let h = TestHarness::new("verbose-update-timings");
        h.set_next_flake_lock("rev-verbose", "sha256-verbose=", "other-verbose");
        h.set_state("rule-rev-verbose:primary", "cache-miss");
        let out = h.run_nfu(&args);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        success(out);
        let mut phases = Vec::new();
        for line in stderr.lines() {
            let lower = line.to_lowercase();
            if lower.contains("input resolution") || lower.contains("fallback resolution") {
                let has_units = line.split_whitespace().any(|word| {
                    let word = word.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != 'µ');
                    ["ns", "µs", "ms", "s"].iter().any(|unit| {
                        word.strip_suffix(unit)
                            .is_some_and(|value| value.parse::<f64>().is_ok())
                    })
                });
                if has_units {
                    phases.push(if lower.contains("input resolution") {
                        "inputs"
                    } else {
                        "fallback"
                    });
                }
            }
        }
        assert_eq!(phases, ["inputs", "fallback"], "{stderr}");
        assert!(stderr.contains("resolved via nixpkgs-stable"), "{stderr}");
        observed.push(phases);
    }
    assert_eq!(observed[0], observed[1]);
}

#[test]
fn build_streams_configured_runner_and_keeps_json_clean() {
    let h = TestHarness::new("build-nom");
    rewrite_config(&h, |cfg| {
        "build_command = [\"nom\", \"build\", \"--no-link\", \"{target}\"]\n".to_owned() + &cfg
    });
    let runner = h.bin_dir.join("nom");
    fs::write(
        &runner,
        "#!/bin/sh\necho nom-live-stdout\necho nom-live-stderr >&2\nexec nix \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();

    let streamed = h.run_nfu(&["build", "-v"]);
    let stderr = String::from_utf8_lossy(&streamed.stderr).into_owned();
    let stdout = success(streamed);
    assert!(stderr.contains("nom-live-stderr"), "{stderr}");
    assert!(stdout.contains("nom-live-stdout"), "{stdout}");
    assert_eq!(stdout.matches(FIXTURE_OUT_PATH).count(), 1, "{stdout}");
    assert_eq!(target_realizations(&nix_calls(&h), SYSTEM_INSTALLABLE), 1);

    h.clear_state("nix-calls");
    // The JSON run uses the standard runner, even when verbose was explicitly requested.
    fs::write(&runner, "#!/bin/sh\nexit 77\n").unwrap();
    let json = json_success(h.run_nfu(&["-v", "build", "--json"]));
    assert_eq!(json["outPaths"], serde_json::json!([FIXTURE_OUT_PATH]));
    assert_eq!(json["outLinks"], serde_json::json!([]));
    assert_eq!(target_realizations(&nix_calls(&h), SYSTEM_INSTALLABLE), 1);
}

#[test]
fn update_explains_missing_secondary_and_continues() {
    for (setting, expected) in [
        ("", "not configured"),
        ("secondary = \"missing-stable\"\n", "missing-stable"),
    ] {
        let h = TestHarness::new("secondary-not-available");
        rewrite_config(&h, |cfg| {
            cfg.replace("secondary = \"nixpkgs-stable\"\n", setting)
                .replace(
                    "enable = true",
                    "enable = true\norder = [\"primary\", \"secondary\", \"build\"]",
                )
        });
        h.set_state("rule-rev-init:primary", "cache-miss");
        let out = h.run_nfu(&["update", "--locked", "-v"]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let stdout = success(out);
        assert!(
            stderr.contains("secondary") && stderr.contains(expected),
            "{stderr}"
        );
        assert!(stderr.contains("resolved via build"), "{stderr}");
        assert!(stdout.contains("qutebrowser"), "{stdout}");
    }
}

#[test]
fn update_explains_secondary_cache_miss() {
    let h = TestHarness::new("secondary-cache-miss");
    rewrite_config(&h, |cfg| cfg.replace("qutebrowser", "firefox"));
    h.set_next_flake_lock("rev-secondary", "sha256-secondary=", "other-secondary");
    h.set_state("rule-rev-secondary:primary", "cache-miss");
    h.set_state("rule-rev-secondary:stable", "cache-miss");
    let locks = (h.read_flake_lock(), h.read_nfu_lock());
    let miss = failure(h.run_nfu(&["update", "--json"]), 1);
    assert!(
        miss.contains("nixpkgs-stable")
            && (miss.contains("cache miss") || miss.contains("requires local build")),
        "{miss}"
    );
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);

    h.clear_state("rule-rev-secondary:stable");
    h.set_state("secondary-network-error", "1");
    let network = failure(h.run_nfu(&["update", "--json"]), 1);
    assert!(
        network.contains("network") && network.contains("nixpkgs-stable"),
        "{network}"
    );
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
}

#[test]
fn init_accepts_explicit_flake_attr_and_package_root() {
    let h = TestHarness::new("init-flake-attr");
    let attr = "packages.x86_64-linux.default";
    fs::write(
        h.repo_dir.join("flake.nix"),
        "{ outputs = _: { packages.x86_64-linux.default = {}; }; }\n",
    )
    .unwrap();
    let existing_config = fs::read(h.repo_dir.join("nfu.toml")).unwrap();
    failure(
        h.run_nfu(&["init", "--attr", attr, "--mode", "auto", "--force"]),
        2,
    );
    failure(
        h.run_nfu(&["init", "--pkgs-attr", "packages.x86_64-linux", "--force"]),
        2,
    );
    assert_eq!(
        fs::read(h.repo_dir.join("nfu.toml")).unwrap(),
        existing_config
    );

    fs::remove_file(h.repo_dir.join("nfu.toml")).unwrap();
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let default = json_success(h.run_nfu(&["init", "--attr", attr, "--json"]));
    assert_eq!(default["target"], "default");
    assert_eq!(default["type"], "flake-attr");
    assert_eq!(default["attr"], attr);
    let cfg_raw = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    let cfg: toml::Value = toml::from_str(&cfg_raw).unwrap();
    assert_eq!(
        cfg["targets"]["default"]["type"].as_str(),
        Some("flake-attr")
    );
    assert_eq!(cfg["targets"]["default"]["attr"].as_str(), Some(attr));
    assert!(cfg["targets"]["default"].get("pkgs_attr").is_none());
    assert_eq!(cfg["packages"]["mode"].as_str(), Some("explicit"));
    assert!(cfg["packages"]["include"].as_array().unwrap().is_empty());
    assert!(h.repo_dir.join("nfu.lock").is_file());

    h.clear_state("nix-calls");
    assert_eq!(
        json_success(h.run_nfu(&["update", "--json"]))["target"],
        "default"
    );
    assert_eq!(
        json_success(h.run_nfu(&["build", "--json"]))["outPaths"],
        serde_json::json!([FIXTURE_OUT_PATH])
    );
    let calls = nix_calls(&h);
    let target = format!(".#{attr}");
    assert_eq!(target_realizations(&calls, &target), 1, "{calls:?}");
    assert!(
        calls.iter().all(|call| !call.contains("discoverExplicit")
            && !call.contains(".pkgs.")
            && (!call.starts_with("build ") || call.contains(&target))),
        "{calls:?}"
    );

    let app = json_success(h.run_nfu(&[
        "init",
        "--attr",
        attr,
        "--target",
        "app",
        "--pkgs-attr",
        "packages.x86_64-linux",
        "--mode",
        "explicit",
        "--force",
        "--json",
    ]));
    assert_eq!(app["target"], "app");
    assert_eq!(app["type"], "flake-attr");
    assert_eq!(app["attr"], attr);
    let cfg_raw = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    let cfg: toml::Value = toml::from_str(&cfg_raw).unwrap();
    assert_eq!(
        cfg["targets"]["app"]["pkgs_attr"].as_str(),
        Some("packages.x86_64-linux")
    );

    let missing = failure(
        h.run_nfu(&[
            "init",
            "--attr",
            "packages.x86_64-linux.default-missing",
            "--force",
            "--validate-baseline",
            "--json",
        ]),
        1,
    );
    assert!(missing.contains("default-missing"), "{missing}");
}

#[test]
fn update_fast_path_skips_probes_when_unchanged_without_overrides_across_build_and_commit() {
    let h = TestHarness::new("update-fast-path-clean");
    h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");
    json_success(h.run_nfu(&["update", "--json"]));
    assert!(h.repo_dir.join(".git/nfu/last-update.json").is_file());

    // 2nd run with unchanged flake.lock & 0 overrides -> skips eval/build/path-info.
    h.clear_state("nix-calls");
    let second = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(second["flakeLockChanged"], false);
    assert_eq!(second["nfuLockChanged"], false);
    let calls = nix_calls(&h);
    assert!(
        calls.iter().any(|c| c.starts_with("flake update")),
        "{calls:?}"
    );
    assert!(
        calls.iter().all(|c| !c.starts_with("eval ")
            && !c.starts_with("build ")
            && !c.starts_with("path-info")),
        "{calls:?}"
    );

    // Building and committing both lockfiles must preserve the fast-path.
    json_success(h.run_nfu(&["build", "--json"]));
    h.git(&["add", "flake.lock", "nfu.lock"]);
    h.git(&["commit", "-m", "chore: commit validated locks"]);
    h.clear_state("nix-calls");
    let after_commit = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(after_commit["flakeLockChanged"], false);
    assert_eq!(after_commit["nfuLockChanged"], false);
    let calls_after_commit = nix_calls(&h);
    assert!(
        calls_after_commit.iter().all(|c| !c.starts_with("eval ")
            && !c.starts_with("build ")
            && !c.starts_with("path-info")),
        "{calls_after_commit:?}"
    );

    // Editing a tracked source file invalidates the fast-path and forces full evaluation.
    fs::write(
        h.repo_dir.join("flake.nix"),
        "{ outputs = _: {}; } # edited\n",
    )
    .unwrap();
    h.clear_state("nix-calls");
    json_success(h.run_nfu(&["update", "--json"]));
    let calls_after_edit = nix_calls(&h);
    assert!(
        calls_after_edit.iter().any(|c| c.starts_with("eval "))
            && calls_after_edit
                .iter()
                .any(|c| c.contains("system.build.toplevel")),
        "{calls_after_edit:?}"
    );

    // `--locked` always bypasses the fast-path even when nothing changed.
    h.clear_state("nix-calls");
    json_success(h.run_nfu(&["update", "--locked", "--json"]));
    let calls_locked = nix_calls(&h);
    assert!(
        calls_locked.iter().any(|c| c.starts_with("eval "))
            && calls_locked
                .iter()
                .any(|c| c.contains("system.build.toplevel")),
        "{calls_locked:?}"
    );
}

#[test]
fn update_summarizes_fallbacks_and_keeps_verbose_and_json_details() {
    let h = archive_fixture();
    let locks = (h.read_flake_lock(), h.read_nfu_lock());

    let preview = success(h.run_nfu(&["update", "--dry-run"]));
    assert!(
        preview.contains(
            "[opened] qutebrowser  primary -> release (cccccccccccc)  primary: cache miss"
        ),
        "{preview}"
    );
    assert!(!preview.contains("requires local build"), "{preview}");
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);

    let prepared = success(h.run_nfu(&["update"]));
    assert!(
        prepared.contains(
            "[opened] qutebrowser  primary -> release (cccccccccccc)  primary: cache miss"
        ),
        "{prepared}"
    );
    assert!(!prepared.contains("requires local build"), "{prepared}");

    let locked = success(h.run_nfu(&["update", "--locked"]));
    assert!(
        locked.contains("[kept] qutebrowser  release (cccccccccccc)  primary: cache miss"),
        "{locked}"
    );
    assert!(!locked.contains("requires local build"), "{locked}");

    let verbose = success(h.run_nfu(&["-v", "update", "--locked"]));
    let json = json_success(h.run_nfu(&["update", "--locked", "--json"]));
    let verbose_json = json_success(h.run_nfu(&["update", "--locked", "-v", "--json"]));
    assert_eq!(json, verbose_json);
    let detail = json["transitions"][0]["reason"].as_str().unwrap();
    assert!(
        detail.contains("requires local build") && detail.contains("; "),
        "{detail}"
    );
    assert!(
        verbose.contains(&format!("    detail: {detail}\n")),
        "{verbose}"
    );
}

#[test]
fn update_fast_path_reprobes_only_active_overrides_and_reuses_release_cache() {
    let h = archive_fixture();
    rewrite_config(&h, |cfg| {
        cfg.replace(
            "include = [\"qutebrowser\"]",
            "include = [\"hello\", \"qutebrowser\"]",
        )
    });
    h.git(&["commit", "-am", "test: add healthy sibling package"]);

    // 1st run resolves qutebrowser to release (cccccccccccc) 2/10 and persists both caches.
    let first = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(first["transitions"][0]["kind"], "opened");
    assert!(h.repo_dir.join(".git/nfu/release-cache.json").is_file());
    assert!(h.repo_dir.join(".git/nfu/last-update.json").is_file());

    // Disable curl to prove 2nd run hits the persistent S3 cache and skips healthy packages + toplevel.
    let curl = h.bin_dir.join("curl");
    fs::write(&curl, "#!/bin/sh\necho unexpected curl >&2\nexit 1\n").unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
    h.clear_state("nix-calls");
    h.clear_state("probed-packages");

    let second_human = success(h.run_nfu(&["update", "-v"]));
    let expected_rev = "cccccccccccc";
    assert!(
        second_human.contains(&format!(
            "[kept] qutebrowser  release ({expected_rev})  primary: cache miss"
        )),
        "{second_human}"
    );
    assert!(second_human.contains("    detail: "), "{second_human}");
    assert!(
        !second_human.contains(&format!(
            "release ({expected_rev}) -> release ({expected_rev})"
        )),
        "{second_human}"
    );
    let calls_second = nix_calls(&h);
    assert!(
        calls_second
            .iter()
            .all(|c| !c.starts_with("flake metadata") && !c.contains("system.build.toplevel")),
        "{calls_second:?}"
    );
    let probed = fs::read_to_string(h.state_dir.join("probed-packages")).unwrap();
    assert!(!probed.contains("hello"), "{probed}");
    assert!(probed.contains("qutebrowser"), "{probed}");

    // JSON output preserves both `from` and `to` on `kept`.
    let second_json = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(second_json["transitions"][0]["kind"], "kept");
    assert_eq!(
        second_json["transitions"][0]["from"],
        format!("release ({expected_rev})")
    );
    assert_eq!(
        second_json["transitions"][0]["to"],
        format!("release ({expected_rev})")
    );

    // When 1/10 (bbbbbbbbbbbb) becomes available in cache, targeted re-probe switches and validates toplevel.
    h.set_state("allow-bbbb", "1");
    h.clear_state("nix-calls");
    let switched = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(switched["transitions"][0]["kind"], "switched");
    assert_eq!(switched["transitions"][0]["to"], "release (bbbbbbbbbbbb)");
    assert!(
        nix_calls(&h)
            .iter()
            .any(|c| c.contains("system.build.toplevel"))
    );

    // When 1/10 (bbbbbbbbbbbb) loses a dependency in cache, fast-path revalidates and switches back to 2/10 (cccccccccccc).
    h.clear_state("allow-bbbb");
    h.clear_state("nix-calls");
    let switched_back = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(switched_back["transitions"][0]["kind"], "switched");
    assert_eq!(
        switched_back["transitions"][0]["to"],
        "release (cccccccccccc)"
    );
    assert!(
        nix_calls(&h)
            .iter()
            .any(|c| c.contains("system.build.toplevel"))
    );

    // An inconclusive remote cache query during fast-path revalidation aborts without modifying locks.
    let locks_before_net = (h.read_flake_lock(), h.read_nfu_lock());
    h.set_state("inconclusive", "1");
    let net_fail = h.run_nfu(&["update", "--json"]);
    assert_eq!(net_fail.status.code(), Some(1));
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks_before_net);
    h.clear_state("inconclusive");

    // When primary recovers, targeted re-probe removes the override and validates toplevel.
    h.clear_state(&format!("rule-{}:primary", "a".repeat(40)));
    h.clear_state("nix-calls");
    let recovered = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(recovered["transitions"][0]["kind"], "removed");
    assert_eq!(recovered["transitions"][0]["to"], "primary");
    assert!(
        nix_calls(&h)
            .iter()
            .any(|c| c.contains("system.build.toplevel"))
    );
}

#[test]
fn update_cache_ignores_access_token_rotation_and_invalidates_on_substituter_change() {
    let h = TestHarness::new("update-cache-access-tokens");
    h.set_state(
        "effective-nix-config",
        r#"{"access-tokens":{"value":["github.com=token-1"]},"substituters":{"value":["https://cache.nixos.org"]}}"#,
    );
    let first = h
        .nfu_command(&["update", "--json"])
        .env("NIX_CONFIG", "access-tokens = github.com=token-1")
        .output()
        .unwrap();
    json_success(first);

    // Rotating access-tokens in both NIX_CONFIG and `nix config show` must preserve the fast-path.
    h.set_state(
        "effective-nix-config",
        r#"{"access-tokens":{"value":["github.com=token-2"]},"substituters":{"value":["https://cache.nixos.org"]}}"#,
    );
    h.clear_state("nix-calls");
    let rotated = h
        .nfu_command(&["update", "--json"])
        .env("NIX_CONFIG", "access-tokens = github.com=token-2")
        .output()
        .unwrap();
    json_success(rotated);
    let calls_rotated = nix_calls(&h);
    assert!(
        calls_rotated
            .iter()
            .all(|c| !c.starts_with("eval ") && !c.starts_with("build ")),
        "{calls_rotated:?}"
    );

    // Changing substituters must invalidate the fast-path.
    h.set_state(
        "effective-nix-config",
        r#"{"access-tokens":{"value":["github.com=token-2"]},"substituters":{"value":["https://other.example"]}}"#,
    );
    h.clear_state("nix-calls");
    let changed_sub = h
        .nfu_command(&["update", "--json"])
        .env("NIX_CONFIG", "access-tokens = github.com=token-2")
        .output()
        .unwrap();
    json_success(changed_sub);
    let calls_sub = nix_calls(&h);
    assert!(
        calls_sub.iter().any(|c| c.starts_with("eval "))
            && calls_sub
                .iter()
                .any(|c| c.contains("system.build.toplevel")),
        "{calls_sub:?}"
    );
}

#[test]
fn rollback_preserves_locks_when_git_show_fails_and_handles_historically_missing_nfu_lock() {
    let h = TestHarness::new("rollback-git-show-error");
    let committed_nfu = "{\n  \"overrides\": {\n    \"qutebrowser\": {\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\",\n      \"source\": \"input\"\n    }\n  },\n  \"version\": 1\n}\n";
    fs::write(h.repo_dir.join("nfu.lock"), committed_nfu).unwrap();
    h.git(&["add", "nfu.lock"]);
    h.git(&["commit", "-m", "chore: commit override"]);

    let dirty_flake = make_flake_lock("rev-dirty", "sha256-dirty=", "other-dirty");
    let dirty_nfu = "{\n  \"overrides\": {\n    \"hello\": {\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\",\n      \"source\": \"input\"\n    }\n  },\n  \"version\": 1\n}\n";
    fs::write(h.repo_dir.join("flake.lock"), &dirty_flake).unwrap();
    fs::write(h.repo_dir.join("nfu.lock"), dirty_nfu).unwrap();

    // Inject exit 128 only on `git show HEAD:nfu.lock`.
    let git_wrapper = h.bin_dir.join("git");
    fs::write(
        &git_wrapper,
        "#!/bin/sh\nif [ \"${1:-}\" = show ] && [ \"${2:-}\" = HEAD:nfu.lock ]; then\n  echo \"fatal: simulated git show failure\" >&2\n  exit 128\nfi\nPATH=\"${PATH#*:}\"\nexec git \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&git_wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let failed = h.run_nfu(&["rollback", "--all", "--json"]);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(h.read_flake_lock(), dirty_flake);
    assert_eq!(h.read_nfu_lock(), dirty_nfu);

    // Without the injected failure, rollback restores the committed override.
    fs::remove_file(&git_wrapper).unwrap();
    let recovered = json_success(h.run_nfu(&["rollback", "--all", "--json"]));
    assert_eq!(recovered["mode"], "uncommitted");
    assert_eq!(h.read_nfu_lock(), committed_nfu);

    // Rolling back to a commit that genuinely pre-dated nfu.lock writes an empty lock.
    let h_missing = TestHarness::new("rollback-missing-nfu-lock");
    h_missing.git(&["rm", "nfu.lock"]);
    h_missing.git(&["commit", "-m", "chore: pre-nfu commit without nfu.lock"]);
    fs::write(
        h_missing.repo_dir.join("flake.lock"),
        make_flake_lock("rev-after", "sha256-after=", "other-after"),
    )
    .unwrap();
    fs::write(h_missing.repo_dir.join("nfu.lock"), committed_nfu).unwrap();
    h_missing.git(&["add", "flake.lock", "nfu.lock"]);
    h_missing.git(&["commit", "-m", "chore: add nfu.lock"]);

    let rb_missing = json_success(h_missing.run_nfu(&["rollback", "--all", "--json"]));
    assert_eq!(rb_missing["mode"], "previous-lock");
    assert_eq!(
        h_missing.read_nfu_lock(),
        "{\n  \"overrides\": {},\n  \"version\": 1\n}\n"
    );
}

#[test]
fn sensitive_cache_url_never_persists_in_preview_or_update_cache_even_with_fallback_disabled() {
    for enable in ["false", "true"] {
        let h = TestHarness::new(&format!("sensitive-cache-enable-{enable}"));
        let secret_url =
            "https://alice:MARKER-SECRET@cache.example.invalid/unused?token=MARKER-TOKEN";
        rewrite_config(&h, |cfg| {
            cfg.replace(
                "[fallback]\nenable = true",
                &format!(
                    "[fallback]\nenable = {enable}\norder = [\"primary\", \"cache:{secret_url}\"]"
                ),
            )
        });
        h.git(&["commit", "-am", "test: configure sensitive cache url"]);

        let dry = json_success(h.run_nfu(&["update", "--locked", "--dry-run", "--json"]));
        assert_eq!(dry["phase"], "preview");
        let preview_path = h.repo_dir.join(".git/nfu/preview.json");
        let preview_raw = fs::read_to_string(&preview_path).unwrap();
        for marker in ["MARKER-SECRET", "MARKER-TOKEN", "alice"] {
            assert!(
                !preview_raw.contains(marker),
                "preview.json leaked {marker}"
            );
        }

        let upd = json_success(h.run_nfu(&["update", "--locked", "--json"]));
        assert_eq!(upd["phase"], "prepared");
        let cache_path = h.repo_dir.join(".git/nfu/last-update.json");
        if let Ok(cache_raw) = fs::read_to_string(&cache_path) {
            for marker in ["MARKER-SECRET", "MARKER-TOKEN", "alice"] {
                assert!(
                    !cache_raw.contains(marker),
                    "last-update.json leaked {marker}"
                );
            }
        }
    }
}

#[test]
fn update_after_build_does_not_invalidate_nfu_lock_with_history_counts() {
    let h = TestHarness::new("no-self-invalidation-loop");
    h.set_state("rule-rev-init:primary", "cache-miss");

    // 1. First update opens secondary because there is no prior primary history.
    let first = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(first["transitions"][0]["kind"], "opened");
    let lock_after_first = h.read_nfu_lock();
    assert!(
        !lock_after_first.contains("history record(s)"),
        "volatile history counts must not be written to nfu.lock: {lock_after_first}"
    );

    // 2. Build records a secondary receipt in history.jsonl; status becomes validated.
    json_success(h.run_nfu(&["build", "--json"]));
    let status_before = json_success(h.run_nfu(&["status", "--json"]));
    assert_eq!(status_before["lockPairStatus"], "validated");

    // 3. Re-running update without upstream changes must keep nfu.lock byte-identical and status validated.
    let second = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(second["flakeLockChanged"], false);
    assert_eq!(second["nfuLockChanged"], false);
    assert_eq!(h.read_nfu_lock(), lock_after_first);

    let status_after = json_success(h.run_nfu(&["status", "--json"]));
    assert_eq!(status_after["lockPairStatus"], "validated");
}
