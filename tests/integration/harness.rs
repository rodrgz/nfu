use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(super) struct TestHarness {
    _temp: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) repo_dir: PathBuf,
    pub(super) bin_dir: PathBuf,
    pub(super) state_dir: PathBuf,
}

impl TestHarness {
    pub(super) fn new(name: &str) -> Self {
        // The path goes into PATH, which ':' would split.
        let name = name.replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        let temp = tempfile::Builder::new()
            .prefix(&format!("nfu-inttest-{name}-"))
            .tempdir()
            .unwrap();
        // The temporary directory of macOS is behind a symlink, and git
        // reports resolved paths.
        let root = fs::canonicalize(temp.path()).unwrap();
        let repo_dir = root.join("repo");
        let bin_dir = root.join("fake-bin");
        let state_dir = root.join("fake-state");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        let harness = Self {
            _temp: temp,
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
        fs::write(
            self.repo_dir.join("flake.nix"),
            flake_nix(&default_output()),
        )
        .unwrap();
        fs::write(
            self.repo_dir.join("flake.lock"),
            make_flake_lock("rev-init", "sha256-init=", "other-init"),
        )
        .unwrap();
        fs::write(
            self.repo_dir.join("nfu.lock"),
            "{\n  \"targets\": {},\n  \"version\": 1\n}\n",
        )
        .unwrap();
        self.git(&["add", "flake.nix", "flake.lock", "nfu.lock"]);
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

# The `nfu` output of the flake, which the fixture keeps in a comment.
nfu_output() {{ sed -n '/^\/\* nfu$/,/^\*\/$/p' flake.nix 2>/dev/null | sed '1d;$d'; }}

qb_override_source() {{
  if [ ! -f nfu.lock ]; then echo "primary"; return; fi
  if [ "$(nfu_output | grep -c '"attr":')" -gt 1 ] && grep -q '^  "targets": {{$' nfu.lock; then
    lock_content=$(sed -n '/^    "'"${{TARGET_BLOCK:-host}}"'": {{/,/^    }}/p' nfu.lock)
  else
    lock_content=$(cat nfu.lock)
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

# What the candidate under test does: `broken`, `type-error` or `dry-run-fails`,
# set for each source that qb_override_source can name.
candidate() {{ read_flag "candidate-$(qb_override_source)"; }}

# `sed -i` takes other arguments on macOS.
rewrite_lock() {{ sed "$1" flake.lock > "$STATE_DIR/rewritten.lock" && cp "$STATE_DIR/rewritten.lock" flake.lock; }}

# The recorded answer of real Nix, without the brackets of its list.
recorded() {{ sed 's/^\[//; s/\]$//' "{inspect_fixtures}/$1.json"; }}

# One element of the answer to the inspection of the package named `$1`.
inspect_one() {{
  src="$(qb_override_source)"
  case "$(candidate)" in
    broken) recorded broken; return ;;
    type-error) cat "{inspect_fixtures}/type-error.stderr" >&2; exit 1 ;;
  esac
  if [ "$1" = editor ] && [ "$src" = stable ] && [ -f "$STATE_DIR/fail-secondary-editor-drv" ]; then
    recorded broken; return
  fi
  version=""
  case "$1" in
    qutebrowser | firefox) version=3.6.0 ;;
    editor) if [ ! -f "$STATE_DIR/fail-editor-version" ]; then version=2.0.0; fi ;;
  esac
  input=$(sed -n 's/.*"input": "\([^"]*\)".*/\1/p' nfu.lock | head -n 1)
  nar_hash=$(sed -n 's/.*"narHash": "\([^"]*\)".*/\1/p' nfu.lock | head -n 1)
  revision="${{src#lkg:}}"
  if [ -f "$STATE_DIR/ignore-overlay" ]; then
    input=ignored; nar_hash=ignored; revision=ignored
  fi
  recorded evaluates | sed "s|\"version\":\"[^\"]*\"|\"version\":\"$version\"|; \
    s|\"nfuInput\":\"[^\"]*\"|\"nfuInput\":\"$input\"|; \
    s|\"nfuRevision\":\"[^\"]*\"|\"nfuRevision\":\"$revision\"|; \
    s|\"nfuNarHash\":\"[^\"]*\"|\"nfuNarHash\":\"$nar_hash\"|"
}}

sub="${{1:-}}"
shift || true

if [ "$sub" = "--version" ]; then
  echo "nix (Nix) 2.36.1"
  exit 0
fi
printf '%s %s\n' "$sub" "$*" >> "$STATE_DIR/nix-calls"
# The target that this call is about, when its installable or expression says.
TARGET_BLOCK=$(printf '%s' "$*" | grep -o 'Configurations\.[A-Za-z0-9_-]*' | head -n 1 | cut -d. -f2 || true)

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
        if [ "${{1:-}} ${{2:-}} ${{3:-}}" != "--option warn-dirty true" ]; then
          echo "fake nix: expected --option warn-dirty true" >&2
          exit 99
        fi
        shift 3
        if [ -f "$STATE_DIR/update-stderr" ]; then
          # Exit 0 without writing the lock. The recorded flake is the worktree.
          sed "s|/fixture/main|$(pwd -P)|g" "$STATE_DIR/update-stderr" >&2
          exit 0
        fi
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
        if [ -f "$STATE_DIR/prompt-update" ]; then
          # Ask on the terminal, as git and ssh do, and fail as git does without one.
          if ! (exec < /dev/tty) 2>/dev/null; then
            echo "fatal: could not read Username for 'https://example.org': No such device or address" >&2
            echo "error: Failed to fetch git repository 'https://example.org/private'" >&2
            exit 1
          fi
          read -r answer < /dev/tty
        fi
        if [ -f "$STATE_DIR/block-update-tree" ]; then
          # Block with a descendant, to see that the whole group is killed.
          printf '%s\n' "$PWD" > "$STATE_DIR/active-worktree"
          sleep 60 &
          printf '%s\n' "$!" > "$STATE_DIR/descendant.tmp"
          mv "$STATE_DIR/descendant.tmp" "$STATE_DIR/descendant"
          wait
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
              rewrite_lock 's/"rev": "rev-init"/"rev": "rev-1"/g; s/"narHash": "sha256-init="/"narHash": "sha256-1="/g'
            elif [ "$inp" = "other" ]; then
              rewrite_lock 's/"rev": "other-init"/"rev": "other-2"/g; s/"narHash": "sha256-other-init="/"narHash": "sha256-other-2="/g'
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
    case "$all_args" in
      *" .#.nfu" | *" .#. --apply outputs: outputs ? nfu" | *" .#. --apply builtins.attrNames")
        if [ -f "$STATE_DIR/outputs-error" ]; then
          cat "$STATE_DIR/outputs-error" >&2
          exit 1
        fi
        # As real Nix does for a flake with inputs and no lock.
        if [ ! -f flake.lock ]; then
          echo "error: flake 'git+file://$PWD' requires lock file changes but they're not allowed due to '--no-update-lock-file'" >&2
          exit 1
        fi
        case "$all_args" in
          *" .#.nfu")
            # What happens in the checkout while nfu reads the output, by the
            # number of the read.
            read=$(grep -cFx "eval $all_args" "$STATE_DIR/nix-calls")
            if [ -d "$STATE_DIR/edit-at-read-$read" ]; then
              cp -R "$STATE_DIR/edit-at-read-$read/." "{repo_dir}/"
            fi
            if [ -f "$STATE_DIR/block-at-read-$read" ]; then
              printf '%s\n' "$PWD" > "$STATE_DIR/active-worktree"
              exec sleep 60
            fi
            ;;
        esac
        # Tracked files of the worktree can make its evaluation fail.
        if [ -s eval-error ]; then
          cat eval-error >&2
          exit 1
        fi
        output=$(nfu_output)
        case "$all_args" in
          *builtins.attrNames) echo '["nixosConfigurations","nfu"]' ;;
          *" .#.nfu")
            # Only this output fails; the flake itself evaluates.
            if [ -f "$STATE_DIR/nfu-output-error" ]; then
              cat "$STATE_DIR/nfu-output-error" >&2
              exit 1
            fi
            if [ -z "$output" ]; then
              echo "error: flake 'git+file://$PWD' does not provide attribute 'nfu'" >&2
              exit 1
            fi
            printf '%s\n' "$output"
            ;;
          *) if [ -n "$output" ]; then echo true; else echo false; fi ;;
        esac
        exit 0
        ;;
    esac
    if echo "$all_args" | grep -q 'inputs\.self\.submodules'; then
      if grep -q 'self\.submodules = true' flake.nix; then echo true; else echo false; fi
      exit 0
    fi
    if echo "$all_args" | grep -q 'map inspect'; then
      names=$(printf '%s\n' "$all_args" |
        sed -n 's/^ *{{ base = \[ \(.*\) \]; check = \[ .* \]; }}$/\1/p' |
        sed 's/" "/./g; s/"//g')
      answer=""
      for name in $names; do
        element=$(inspect_one "$name") || exit 1
        answer="$answer${{answer:+,}}$element"
      done
      printf '[%s]\n' "$answer"
      exit 0
    fi
    if echo "$all_args" | grep -q 'stdenv\.hostPlatform\.system or null'; then
      if [ -f "$STATE_DIR/fail-package-set" ]; then
        cat "{inspect_fixtures}/type-error.stderr" >&2
        exit 1
      fi
      echo true
      exit 0
    fi
    if echo "$all_args" | grep -q '\.passthru\.nfuInput'; then
      case "$(candidate)" in
        broken) cat "{inspect_fixtures}/broken.stderr" >&2; exit 1 ;;
        type-error) cat "{inspect_fixtures}/type-error.stderr" >&2; exit 1 ;;
      esac
      if [ -f "$STATE_DIR/ignore-overlay" ]; then echo ignored; exit 0; fi
      sed -n 's/.*"input": "\([^"]*\)".*/\1/p' nfu.lock | head -n 1
      exit 0
    fi
    if echo "$all_args" | grep -q '\.passthru\.nfuNarHash'; then
      if [ -f "$STATE_DIR/ignore-overlay" ]; then echo ignored; exit 0; fi
      sed -n 's/.*"narHash": "\([^"]*\)".*/\1/p' nfu.lock | head -n 1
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
    # The whole target, asked why discovery could not name a package.
    if echo "$all_args" | grep -q -- "--apply x: builtins\.seq x\.drvPath true$"; then
      if [ -f "$STATE_DIR/target-eval-stderr" ]; then
        cat "$STATE_DIR/target-eval-stderr" >&2
        exit 1
      fi
      echo true
      exit 0
    fi
    if ! echo "$all_args" | grep -q -- "--apply" && echo "$all_args" | grep -q "hello\.drvPath"; then
      echo "error: unexpected hello.drvPath preflight" >&2
      exit 1
    fi
    # The `drvPath` of one package: asked of the installable, or through
    # `--apply` on the package set.
    if echo "$all_args" | grep -q 'pkgs: builtins\.seq pkgs\."' ||
      {{ ! echo "$all_args" | grep -q -- "--apply" && echo "$all_args" | grep -q "\.drvPath"; }}; then
      src="$(qb_override_source)"
      # A package that fails on the primary also fails here. A test can name the
      # one attribute that fails, and what Nix says.
      if [ "$src" = primary ] && [ "$(read_flag "rule-$(cur_rev):primary")" = eval-fail ]; then
        failing=$(read_flag eval-fail-attr)
        if [ -z "$failing" ] || echo "$all_args" | grep -q "$failing\"*\.drvPath"; then
          # Real Nix reports a type error in an installable as a missing
          # attribute.
          if ! echo "$all_args" | grep -q -- "--apply" &&
            grep -qs "unexpected argument" "$STATE_DIR/eval-fail-stderr"; then
            echo "error: flake does not provide attribute 'pkg.drvPath'" >&2
          elif [ -f "$STATE_DIR/eval-fail-stderr" ]; then
            cat "$STATE_DIR/eval-fail-stderr" >&2
          else
            cat "{inspect_fixtures}/broken.stderr" >&2
          fi
          exit 1
        fi
      fi
      if [ "$(candidate)" = broken ]; then
        cat "{inspect_fixtures}/broken.stderr" >&2
        exit 1
      fi
      if echo "$all_args" | grep -q "editor\"*\.drvPath" && [ "$src" = "stable" ] && [ -f "$STATE_DIR/fail-secondary-editor-drv" ]; then
        echo "error: attribute 'editor' missing from stable" >&2
        exit 1
      fi
      if echo "$all_args" | grep -q -- "--apply"; then
        echo true
      else
        printf '/nix/store/11111111111111111111111111111111-pkg.drv\n'
      fi
      exit 0
    fi
    if echo "$all_args" | grep -q "_internal.spec"; then
      # A tracked file of the worktree can stand for an enabled module.
      if [ -f module-spec.json ]; then
        cat module-spec.json
        exit 0
      fi
      if [ -f "$STATE_DIR/fail-baseline-policy" ] && [ "$(qb_override_source)" = stable ]; then
        echo "error: baseline policy unavailable" >&2
        exit 1
      fi
      if [ -f "$STATE_DIR/module-spec-error" ]; then
        cat "$STATE_DIR/module-spec-error" >&2
        exit 1
      fi
      # As with `or null`, for a configuration without the module.
      echo null
      exit 0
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
      # As in real Nix, a package that fails to evaluate reports evalOk=false.
      eval_ok=true
      if [ "$(qb_override_source)" = primary ] && [ "$(read_flag "rule-$rev:primary")" = "eval-fail" ]; then
        eval_ok=false
      fi
      include=$(printf '%s\n' "$all_args" | sed -n 's/.*include = \[\(.*\)\];.*/\1/p')
      unevaluable=$(printf '%s\n' "$all_args" | sed -n 's/.*unevaluable = \[\(.*\)\];.*/\1/p')
      type_error=$(read_flag type-error-discovery)
      if [ -n "$type_error" ] && [ "$(qb_override_source)" = primary ]; then
        if echo "$unevaluable" | grep -q "\"$type_error\""; then
          eval_ok=false
        elif echo "$include" | grep -q "\"$type_error\""; then
          cat "{inspect_fixtures}/type-error.stderr" >&2
          exit 1
        fi
      fi
      allow_local="false"
      if echo "$all_args" | grep -q '"qutebrowser" = {{ allowLocalBuild = true;'; then
        allow_local="true"
      fi
      if echo "$all_args" | grep -q '"editor"'; then
        printf '[{{"attr":"editor","checkAttr":"check","allowLocalBuild":false,"evalOk":%s,"drvPath":"/nix/store/55555555555555555555555555555555-check-%s.drv","version":"1.0.0"}}]\n' "$eval_ok" "$rev"
      elif echo "$all_args" | grep -q '"firefox"'; then
        allow_local="false"
        if echo "$all_args" | grep -q '"firefox" = {{ allowLocalBuild = true;'; then
          allow_local="true"
        fi
        printf '[{{"attr":"firefox","checkAttr":"firefox","allowLocalBuild":%s,"evalOk":%s,"drvPath":"/nix/store/11111111111111111111111111111111-firefox-%s.drv","version":"1.0"}}]\n' "$allow_local" "$eval_ok" "$rev"
      elif echo "$all_args" | grep -q '"hello"'; then
        printf '[{{"attr":"hello","checkAttr":"hello","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/00000000000000000000000000000000-hello-%s.drv","version":"2.12.1"}},{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":%s,"evalOk":%s,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}]\n' "$rev" "$allow_local" "$eval_ok" "$rev"
      else
        printf '[{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":%s,"evalOk":%s,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}]\n' "$allow_local" "$eval_ok" "$rev"
      fi
      exit 0
    fi
    if echo "$all_args" | grep -q "nixosConfigurations.host" && echo "$all_args" | grep -q "mkTagOverlay"; then
      rev="$(cur_rev)"
      if [ -f "$STATE_DIR/auto-discovery-stderr" ] && [ "$(qb_override_source)" = primary ]; then
        cat "$STATE_DIR/auto-discovery-stderr" >&2
        exit 1
      fi
      if [ -f "$STATE_DIR/fail-candidate-discovery" ] && [ "$(qb_override_source)" = primary ]; then
        echo "error: candidate discovery unavailable" >&2
        exit 1
      fi
      if [ -f "$STATE_DIR/fail-baseline-discovery" ] && [ "$(qb_override_source)" = stable ]; then
        echo "error: baseline discovery unavailable" >&2
        exit 1
      fi
      if [ -f "$STATE_DIR/partial-discovery" ]; then
        unresolved="$(cat "$STATE_DIR/partial-discovery")"
        printf '{{"packages":[{{"attr":"fclones","checkAttr":"fclones","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/44444444444444444444444444444444-fclones-%s.drv","version":"0.35.0"}}],"incomplete":true,"unresolved":%s}}\n' "$rev" "$unresolved"
        exit 0
      fi
      if echo "$all_args" | grep -Fq 'exclude = [ "qutebrowser" ];'; then
        printf '{{"packages":[],"incomplete":false,"unresolved":[]}}\n'
      elif [ -f packages.txt ] && grep -q "fclones" packages.txt; then
        printf '{{"packages":[{{"attr":"fclones","checkAttr":"fclones","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/44444444444444444444444444444444-fclones-%s.drv","version":"0.35.0"}},{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}],"incomplete":false,"unresolved":[]}}\n' "$rev" "$rev"
      else
        printf '{{"packages":[{{"attr":"qutebrowser","checkAttr":"qutebrowser","allowLocalBuild":false,"evalOk":true,"drvPath":"/nix/store/11111111111111111111111111111111-qutebrowser-%s.drv","version":"3.7.0"}}],"incomplete":false,"unresolved":[]}}\n' "$rev"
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
    exit 0
    ;;
  path-info)
    all_args="$*"
    if [ -f "$STATE_DIR/archive" ]; then
      echo "$*" >> "$STATE_DIR/queries"
      if [ -f "$STATE_DIR/inconclusive" ]; then echo "error: failed to connect" >&2; exit 1; fi
      if echo "$*" | grep -q 'https://empty.example' ||
        {{ [ ! -f "$STATE_DIR/allow-bbbb" ] && echo "$*" | grep -q 'bbbbbbbbbbbb'; }}; then
        echo "error: path '/nix/store/python3.14-pykeepass-4.2.0' is not valid" >&2
        exit 1
      fi
    fi
    if echo "$all_args" | grep -q -- "--recursive"; then
      exit 0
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
      if echo "$all_args" | grep -q '\.pkgs\.' && [ "$(candidate)" = dry-run-fails ]; then
        echo "error: cannot substitute a build input of qutebrowser" >&2
        exit 1
      fi
      if echo "$all_args" | grep -q '\.pkgs\.'; then
        printf '%s %s\n' "$src" "$all_args" >> "$STATE_DIR/probed-packages"
        if [ "$src" = primary ] && [ -f "$STATE_DIR/primary-dry-run" ]; then
          . "$STATE_DIR/primary-dry-run"
        fi
        if [ "$src" != primary ] && [ -f "$STATE_DIR/override-dry-run" ]; then
          . "$STATE_DIR/override-dry-run"
        fi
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
      if echo "$all_args" | grep -q "fclones" && {{ [ ! -f "$STATE_DIR/partial-discovery" ] || ! echo "$all_args" | grep -q "qutebrowser"; }}; then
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
        cp nfu.lock "$STATE_DIR/built-nfu.lock"
        if [ -f "$STATE_DIR/target-build" ]; then
          . "$STATE_DIR/target-build"
        fi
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
            state_dir = self.state_dir.display(),
            repo_dir = self.repo_dir.display(),
            inspect_fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/nix-inspect"),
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

    pub(super) fn set_state(&self, name: &str, value: &str) {
        fs::write(self.state_dir.join(name), value).unwrap();
    }

    /// Makes `nix` give `answer` to every call whose arguments contain `part`,
    /// and record those calls in the state file `answered`.
    pub(super) fn answer_nix_calls_with(&self, part: &str, answer: &str) {
        let nix = self.bin_dir.join("nix");
        let real = self.bin_dir.join("nix-fixture");
        fs::rename(&nix, &real).unwrap();
        fs::write(
            &nix,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n  *'{part}'*) echo call >> '{}/answered'; printf '%s\\n' '{answer}'; exit 0 ;;\nesac\nexec '{}' \"$@\"\n",
                self.state_dir.display(),
                real.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub(super) fn clear_state(&self, name: &str) {
        let _ = fs::remove_file(self.state_dir.join(name));
    }

    pub(super) fn set_next_flake_lock(&self, rev: &str, nar_hash: &str, other_rev: &str) {
        self.set_state(
            "next-flake.lock",
            &make_flake_lock(rev, nar_hash, other_rev),
        );
    }

    pub(super) fn git(&self, args: &[&str]) -> String {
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

    pub(super) fn nfu_command(&self, args: &[&str]) -> Command {
        let mut command = self.command(env!("CARGO_BIN_EXE_nfu"));
        command.args(args);
        command
    }

    pub(super) fn command(&self, bin: &str) -> Command {
        let old_path = std::env::var("PATH").unwrap_or_default();
        let new_path = format!("{}:{}", self.bin_dir.display(), old_path);
        let mut command = Command::new(bin);
        command.current_dir(&self.repo_dir).env("PATH", new_path);
        command
    }

    pub(super) fn run_nfu(&self, args: &[&str]) -> Output {
        self.nfu_command(args).output().expect("run nfu")
    }

    pub(super) fn read_nfu_lock(&self) -> String {
        fs::read_to_string(self.repo_dir.join("nfu.lock")).unwrap()
    }

    pub(super) fn read_flake_lock(&self) -> String {
        fs::read_to_string(self.repo_dir.join("flake.lock")).unwrap()
    }

    pub(super) fn has_any_nfu_ref(&self) -> bool {
        !self.git(&["for-each-ref", "refs/nfu"]).trim().is_empty()
    }
}

pub(super) fn make_flake_lock(nixpkgs_rev: &str, nar_hash: &str, other_rev: &str) -> String {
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

/// The call that reads the `nfu` output, as `nix_calls` records it.
pub(super) const READ_OUTPUTS: &str = "eval --json --no-update-lock-file .#.nfu";

/// The `nfu` output of the fixture: one NixOS target whose entry holds its
/// policy.
pub(super) fn default_output() -> serde_json::Value {
    serde_json::json!({"targets": {"host": {
        "attr": "nixosConfigurations.host",
        "checks": true,
        "inputs": {"primary": "nixpkgs", "secondary": "nixpkgs-stable"},
        "fallback": {"enable": true},
        "packages": {"mode": "explicit", "include": ["qutebrowser"]}
    }}})
}

/// A flake.nix whose `nfu` output is `output`, as the fake `nix` reads it.
pub(super) fn flake_nix(output: &serde_json::Value) -> String {
    format!(
        "{{ outputs = _: {{}}; }}\n/* nfu\n{}\n*/\n",
        serde_json::to_string_pretty(output).unwrap()
    )
}

pub(super) fn read_output(h: &TestHarness) -> serde_json::Value {
    let flake = fs::read_to_string(h.repo_dir.join("flake.nix")).unwrap();
    let output = flake
        .split_once("/* nfu\n")
        .and_then(|(_, rest)| rest.split_once("\n*/"))
        .expect("the fixture flake has an nfu comment")
        .0;
    serde_json::from_str(output).unwrap()
}

/// Changes the `nfu` output of the fixture.
pub(super) fn rewrite_output(h: &TestHarness, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut output = read_output(h);
    edit(&mut output);
    fs::write(h.repo_dir.join("flake.nix"), flake_nix(&output)).unwrap();
}

/// Sets `value` at `key` of the entry of the target `host`. `key` is a path
/// such as `packages/include`.
pub(super) fn set_in_entry(h: &TestHarness, key: &str, value: serde_json::Value) {
    rewrite_output(h, |output| {
        let mut here = &mut output["targets"]["host"];
        for part in key.split('/') {
            here = &mut here[part];
        }
        *here = value;
    });
}

/// Takes every policy key out of the entry of `host`, as the module needs.
pub(super) fn leave_policy_to_the_module(h: &TestHarness) {
    rewrite_output(h, |output| {
        let entry = output["targets"]["host"].as_object_mut().unwrap();
        for key in ["inputs", "fallback", "packages", "buildCommand"] {
            entry.remove(key);
        }
    });
}

pub(super) const FIXTURE_OUT_PATH: &str = "/nix/store/55555555555555555555555555555555-fixture";
pub(super) const SYSTEM_INSTALLABLE: &str =
    ".#nixosConfigurations.host.config.system.build.toplevel";

/// What an enabled module exports when only `enable` is set.
pub(super) fn module_spec() -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "target": null,
        "buildCommand": null,
        "inputs": {"primary": "nixpkgs", "secondary": null},
        "fallback": {"enable": true, "order": null},
        "packages": {"mode": "explicit", "include": [], "exclude": [], "policy": {}}
    })
}

pub(super) fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

pub(super) fn failure(out: Output, code: i32) -> String {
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

/// A failed `--json` run prints one error object on stdout and the same
/// message on stderr.
pub(super) fn json_failure(out: Output, code: i32) -> String {
    assert_eq!(
        out.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(report["error"]["kind"].is_string(), "{report}");
    String::from_utf8(out.stderr).unwrap()
}

/// Runs nfu and checks the failure as `args` asked for it to be reported.
pub(super) fn run_failure(h: &TestHarness, args: &[&str], code: i32) -> String {
    let out = h.run_nfu(args);
    if args.contains(&"--json") {
        json_failure(out, code)
    } else {
        failure(out, code)
    }
}

pub(super) fn json_success(out: Output) -> serde_json::Value {
    let stdout = success(out);
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}\n{stdout}"))
}

pub(super) fn reject_non_regular_files(args: &[&str], paths: &[&str]) {
    for relative in paths {
        for kind in ["fifo", "directory", "symlink"] {
            let h = TestHarness::new("non-regular-file");
            let original: Vec<_> = ["flake.lock", "nfu.lock"]
                .into_iter()
                .filter(|file| file != relative)
                .map(|file| {
                    let path = h.repo_dir.join(file);
                    let bytes = fs::read(&path).unwrap();
                    (path, bytes)
                })
                .collect();
            let path = h.repo_dir.join(relative);
            let referent = h.root.join("referent");
            let payload = fs::read(&path).unwrap();
            fs::rename(&path, &referent).unwrap();
            match kind {
                "fifo" => assert!(h.command("mkfifo").arg(&path).status().unwrap().success()),
                "directory" => fs::create_dir(&path).unwrap(),
                "symlink" => symlink(&referent, &path).unwrap(),
                _ => unreachable!(),
            }
            let before = fs::symlink_metadata(&path).unwrap();
            let mut child = h
                .nfu_command(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    state => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "{args:?} did not exit promptly for {kind} at {relative}: {state:?}"
                        );
                    }
                }
            }
            let out = child.wait_with_output().unwrap();
            let stderr = if args.contains(&"--json") {
                json_failure(out, 1)
            } else {
                failure(out, 1)
            };
            assert!(stderr.contains(*relative), "{kind}: {stderr}");
            assert!(
                stderr.contains("regular file") || stderr.contains("symbolic link"),
                "{kind}: {stderr}"
            );
            let after = fs::symlink_metadata(&path).unwrap();
            assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
            assert_eq!(before.file_type(), after.file_type());
            assert_eq!(fs::read(&referent).unwrap(), payload);
            for (file, bytes) in original {
                assert_eq!(fs::read(&file).unwrap(), bytes, "{}", file.display());
            }
        }
    }
}

pub(super) fn history_path(h: &TestHarness) -> PathBuf {
    h.repo_dir.join(".git/nfu/history.jsonl")
}

pub(super) fn history_records(h: &TestHarness) -> Vec<serde_json::Value> {
    fs::read_to_string(history_path(h))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub(super) fn nix_calls(h: &TestHarness) -> Vec<String> {
    fs::read_to_string(h.state_dir.join("nix-calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

pub(super) fn target_realizations(calls: &[String], installable: &str) -> usize {
    calls
        .iter()
        .filter(|line| {
            line.starts_with("build ") && line.contains(installable) && !line.contains("--dry-run")
        })
        .count()
}

pub(super) fn stable_override_bytes(attr: &str) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "version": 1,
        "targets": {"host": {"primary": "nixpkgs", "overrides": {
            (attr): {
                "source": "input",
                "input": "nixpkgs-stable",
                "reason": "cache-miss",
                "detail": "",
            },
        }}},
    }))
    .unwrap()
}

pub(super) fn write_stable_override(h: &TestHarness, attr: &str) {
    fs::write(h.repo_dir.join("nfu.lock"), stable_override_bytes(attr)).unwrap();
}

pub(super) fn removal_reason<'a>(report: &'a serde_json::Value, package: &str) -> &'a str {
    report["targets"]["host"]["transitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|change| change["package"] == package && change["kind"] == "removed")
        .unwrap_or_else(|| panic!("missing removal of {package}: {report}"))["reason"]
        .as_str()
        .unwrap()
}

/// Starts `stage` and returns once it waits in its worktree for `resume-<stage>`.
pub(super) fn pause_at(h: &TestHarness, stage: &str, pause_flag: &str) -> Child {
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
    child
}

pub(super) fn verify_concurrent_base_changes(stage: &str, pause_flag: &str) {
    for changed in ["HEAD", "flake.lock", "nfu.lock"] {
        let h = TestHarness::new(&format!("{stage}-race-{changed}"));
        h.set_next_flake_lock("rev-prepared", "sha256-prepared=", "other-prepared");
        let child = pause_at(&h, stage, pause_flag);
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
        let stderr = json_failure(child.wait_with_output().unwrap(), 1);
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

pub(super) fn archive_fixture() -> TestHarness {
    let h = TestHarness::new("archive");
    set_in_entry(
        &h,
        "fallback/order",
        serde_json::json!([
            "primary",
            "cache:https://cache.nixos.org",
            "last_known_good"
        ]),
    );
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
