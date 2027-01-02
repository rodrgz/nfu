use super::harness::{TestHarness, rewrite_output, set_in_entry};

#[test]
fn auto_mode_works_without_nix_module_and_explicit_empty_warns() {
    let h = TestHarness::new("auto-and-warn");
    // 1. mode = "auto" WITHOUT programs.nfu module discovers packages via standalone eval.
    set_in_entry(
        &h,
        "packages",
        serde_json::json!({"mode": "auto", "exclude": []}),
    );
    h.git(&["commit", "-am", "chore: switch to standalone auto mode"]);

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
    set_in_entry(
        &h,
        "packages",
        serde_json::json!({"mode": "explicit", "include": []}),
    );
    h.git(&["commit", "-am", "chore: empty explicit list"]);

    let out_empty = h.run_nfu(&["update", "--dry-run"]);
    assert!(out_empty.status.success());
    assert!(String::from_utf8_lossy(&out_empty.stdout).contains("empty include list"));
}

#[test]
fn custom_pkgs_attr_preflight_uses_is_attrs_without_hello() {
    let h = TestHarness::new("custom-pkgs-attr");
    let write = |output: serde_json::Value| rewrite_output(&h, |current| *current = output);
    let custom = |pkgs_attr: &str| {
        serde_json::json!({"targets": {"custom": {
            "attr": "probe",
            "pkgsAttr": pkgs_attr,
            "checks": false,
            "inputs": {"primary": "nixpkgs"},
            "fallback": {"enable": true, "order": ["primary"]},
            "packages": {"mode": "explicit", "include": ["editor"]}
        }}})
    };

    // 1. Minimal flake-attr target with pkgsAttr = "tools", include = ["editor"], no hello -> succeeds!
    write(custom("tools"));
    let out_ok = h.run_nfu(&["update", "--locked", "--json"]);
    assert!(
        out_ok.status.success(),
        "custom pkgs_attr locked update failed: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );

    // 2. pkgsAttr = "absentRoot" -> exits 1 naming absentRoot.
    write(custom("absentRoot"));
    let out_absent = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out_absent.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_absent.stderr).contains("absentRoot"),
        "{}",
        String::from_utf8_lossy(&out_absent.stderr)
    );

    // 3. pkgsAttr = "scalarRoot" -> exits 1 naming scalarRoot.
    write(custom("scalarRoot"));
    let out_scalar = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out_scalar.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_scalar.stderr).contains("scalarRoot"),
        "{}",
        String::from_utf8_lossy(&out_scalar.stderr)
    );

    // 4. Valid `tools` missing `editor` -> passes preflight and fails during package resolution.
    write(custom("tools"));
    h.set_state("missing-editor-in-tools", "1");
    let out_missing_pkg = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out_missing_pkg.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&out_missing_pkg.stderr).contains("editor"),
        "{}",
        String::from_utf8_lossy(&out_missing_pkg.stderr)
    );
    h.clear_state("missing-editor-in-tools");

    // 5. NixOS target with module syntax error -> fails preflight with syntax error.
    write(serde_json::json!({"targets": {"host": {
        "attr": "nixosConfigurations.host",
        "checks": true,
        "inputs": {"primary": "nixpkgs"},
        "packages": {"mode": "explicit", "include": ["qutebrowser"]}
    }}}));
    h.set_state("fail-local-module", "1");
    let out_syntax = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out_syntax.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_syntax.stderr).contains("syntax error"),
        "{}",
        String::from_utf8_lossy(&out_syntax.stderr)
    );
}
