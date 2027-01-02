use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::harness::{
    READ_OUTPUTS, TestHarness, archive_fixture, json_success, nix_calls, set_in_entry, success,
};

#[test]
fn update_fast_path_skips_probes_when_unchanged_without_overrides_across_build_and_commit() {
    let h = TestHarness::new("update-fast-path-clean");
    h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");
    json_success(h.run_nfu(&["update", "--json"]));
    assert!(h.repo_dir.join(".git/nfu/last-update.json").is_file());

    // 2nd run with unchanged flake.lock & 0 overrides -> only reads the outputs,
    // and skips every other eval/build/path-info.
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
        calls
            .iter()
            .all(|c| (!c.starts_with("eval ") || c == READ_OUTPUTS)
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
    // Reading the outputs is the only evaluation.
    let calls_after_commit = nix_calls(&h);
    assert!(
        calls_after_commit
            .iter()
            .all(|c| (!c.starts_with("eval ") || c == READ_OUTPUTS)
                && !c.starts_with("build ")
                && !c.starts_with("path-info")),
        "{calls_after_commit:?}"
    );

    // Editing a tracked source file invalidates the fast-path and forces full evaluation.
    let flake = h.repo_dir.join("flake.nix");
    let original = fs::read_to_string(&flake).unwrap();
    fs::write(&flake, format!("{original}# edited\n")).unwrap();
    h.clear_state("nix-calls");
    json_success(h.run_nfu(&["update", "--json"]));
    let calls_after_edit = nix_calls(&h);
    assert!(
        calls_after_edit
            .iter()
            .any(|c| c.starts_with("eval ") && c != READ_OUTPUTS)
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
        calls_locked
            .iter()
            .any(|c| c.starts_with("eval ") && c != READ_OUTPUTS)
            && calls_locked
                .iter()
                .any(|c| c.contains("system.build.toplevel")),
        "{calls_locked:?}"
    );
}

#[test]
fn update_fast_path_reports_what_the_full_path_reports() {
    for scenario in ["primary", "override", "local-build"] {
        let h = TestHarness::new(&format!("fast-path-parity-{scenario}"));
        h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");
        if scenario != "primary" {
            h.set_state("rule-rev-A:primary", "cache-miss");
        }
        if scenario == "local-build" {
            set_in_entry(
                &h,
                "packages/policy/qutebrowser/allowLocalBuild",
                true.into(),
            );
            h.git(&["commit", "-am", "test: allow a local build"]);
        }
        json_success(h.run_nfu(&["update", "--json"]));

        let run = || {
            h.clear_state("nix-calls");
            let report = json_success(h.run_nfu(&["update", "--json"]));
            let checked_target = nix_calls(&h)
                .iter()
                .any(|call| call.contains("system.build.toplevel"));
            let state = (report, h.read_flake_lock(), h.read_nfu_lock());
            (state, checked_target)
        };
        let (fast, fast_checked_target) = run();
        // Without the saved result, the same state takes the full path.
        fs::remove_file(h.repo_dir.join(".git/nfu/last-update.json")).unwrap();
        let (full, full_checked_target) = run();

        assert!(!fast_checked_target, "{scenario}");
        assert!(full_checked_target, "{scenario}");
        assert_eq!(fast, full, "{scenario}");
        let count = |field: &str| match &full.0["targets"]["host"][field] {
            serde_json::Value::Object(map) => map.len(),
            serde_json::Value::Array(list) => list.len(),
            _ => panic!("{field}: {}", full.0),
        };
        assert_eq!(
            (count("activeOverrides"), count("plannedLocalBuilds")),
            match scenario {
                "override" => (1, 0),
                "local-build" => (0, 1),
                _ => (0, 0),
            },
            "{scenario}"
        );
    }
}

#[test]
fn update_discards_checks_of_another_build_of_nfu() {
    let h = TestHarness::new("fast-path-other-build");
    json_success(h.run_nfu(&["update", "--json"]));
    let path = h.repo_dir.join(".git/nfu/last-update.json");
    let mut stored: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let build = stored["host"]["fingerprint"]["nfuBuild"].clone();
    stored["host"]["fingerprint"]["nfuBuild"] = "another".into();
    fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
    h.clear_state("nix-calls");
    json_success(h.run_nfu(&["update", "--json"]));
    let calls = nix_calls(&h);
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("eval ") && call != READ_OUTPUTS),
        "{calls:?}"
    );
    let replaced: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(replaced["host"]["fingerprint"]["nfuBuild"], build);
}

#[test]
fn update_discards_a_saved_order_that_the_settings_could_not_hold() {
    for order in [
        serde_json::json!(["primary", "primary"]),
        serde_json::json!(["primary", "secondary", "secondary"]),
        serde_json::json!(["secondary"]),
        serde_json::json!([]),
    ] {
        let h = TestHarness::new("fast-path-invalid-order");
        h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");
        h.set_state("rule-rev-A:primary", "cache-miss");
        json_success(h.run_nfu(&["update", "--json"]));
        let path = h.repo_dir.join(".git/nfu/last-update.json");
        let mut stored: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        stored["host"]["policy"]["fallback"]["order"] = order.clone();
        fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();

        h.clear_state("nix-calls");
        json_success(h.run_nfu(&["update", "--json"]));
        assert!(
            nix_calls(&h)
                .iter()
                .any(|call| call.contains("system.build.toplevel")),
            "{order}"
        );
        let replaced: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(
            replaced["host"]["policy"]["fallback"]["order"].is_null(),
            "{order}"
        );
    }
}

#[test]
fn update_fast_path_reprobes_only_active_overrides_and_reuses_release_cache() {
    let h = archive_fixture();
    set_in_entry(
        &h,
        "packages/include",
        serde_json::json!(["hello", "qutebrowser"]),
    );
    h.git(&["commit", "-am", "test: add healthy sibling package"]);

    // 1st run resolves qutebrowser to release (cccccccccccc) 2/10 and persists both caches.
    let first = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(first["targets"]["host"]["transitions"][0]["kind"], "opened");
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
    assert_eq!(
        second_json["targets"]["host"]["transitions"][0]["kind"],
        "kept"
    );
    assert_eq!(
        second_json["targets"]["host"]["transitions"][0]["from"],
        format!("release ({expected_rev})")
    );
    assert_eq!(
        second_json["targets"]["host"]["transitions"][0]["to"],
        format!("release ({expected_rev})")
    );

    // When 1/10 (bbbbbbbbbbbb) becomes available in cache, targeted re-probe switches and validates toplevel.
    h.set_state("allow-bbbb", "1");
    h.clear_state("nix-calls");
    let switched = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(
        switched["targets"]["host"]["transitions"][0]["kind"],
        "switched"
    );
    assert_eq!(
        switched["targets"]["host"]["transitions"][0]["to"],
        "release (bbbbbbbbbbbb)"
    );
    assert!(
        nix_calls(&h)
            .iter()
            .any(|c| c.contains("system.build.toplevel"))
    );

    // When 1/10 (bbbbbbbbbbbb) loses a dependency in cache, fast-path revalidates and switches back to 2/10 (cccccccccccc).
    h.clear_state("allow-bbbb");
    h.clear_state("nix-calls");
    let switched_back = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(
        switched_back["targets"]["host"]["transitions"][0]["kind"],
        "switched"
    );
    assert_eq!(
        switched_back["targets"]["host"]["transitions"][0]["to"],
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
    assert_eq!(net_fail.status.code(), Some(3));
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks_before_net);
    h.clear_state("inconclusive");

    // When primary recovers, targeted re-probe removes the override and validates toplevel.
    h.clear_state(&format!("rule-{}:primary", "a".repeat(40)));
    h.clear_state("nix-calls");
    let recovered = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(
        recovered["targets"]["host"]["transitions"][0]["kind"],
        "removed"
    );
    assert_eq!(
        recovered["targets"]["host"]["transitions"][0]["to"],
        "primary"
    );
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
            .all(|c| (!c.starts_with("eval ") || c == READ_OUTPUTS) && !c.starts_with("build ")),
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
        calls_sub
            .iter()
            .any(|c| c.starts_with("eval ") && c != READ_OUTPUTS)
            && calls_sub
                .iter()
                .any(|c| c.contains("system.build.toplevel")),
        "{calls_sub:?}"
    );
}

#[test]
fn sensitive_cache_url_never_persists_in_preview_or_update_cache_even_with_fallback_disabled() {
    for enable in ["false", "true"] {
        let h = TestHarness::new(&format!("sensitive-cache-enable-{enable}"));
        let secret_url =
            "https://alice:MARKER-SECRET@cache.example.invalid/unused?token=MARKER-TOKEN";
        set_in_entry(
            &h,
            "fallback",
            serde_json::json!({
                "enable": enable == "true",
                "order": ["primary", format!("cache:{secret_url}")]
            }),
        );
        h.git(&["commit", "-am", "test: configure sensitive cache url"]);

        // Without a preview, which would bring results that are clean already.
        let direct = json_success(h.run_nfu(&["update", "--locked", "--json"]));
        assert_eq!(direct["previewReused"], false);
        let cache_path = h.repo_dir.join(".git/nfu/last-update.json");
        if let Ok(cache_raw) = fs::read_to_string(&cache_path) {
            for marker in ["MARKER-SECRET", "MARKER-TOKEN", "alice"] {
                assert!(!cache_raw.contains(marker), "direct update leaked {marker}");
            }
        }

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
