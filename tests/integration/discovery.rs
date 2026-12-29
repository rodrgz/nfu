use std::fs;

use super::harness::TestHarness;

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
