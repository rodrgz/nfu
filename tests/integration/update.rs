use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use super::harness::{
    SYSTEM_INSTALLABLE, TestHarness, archive_fixture, failure, history_path, history_records,
    json_failure, json_success, leave_policy_to_the_module, make_flake_lock, module_spec,
    nix_calls, read_output, removal_reason, rewrite_output, run_failure, set_in_entry,
    stable_override_bytes, success, verify_concurrent_base_changes, write_stable_override,
};

#[test]
fn custom_inputs_can_swap_roles_without_reusing_the_previous_primary_history() {
    let h = TestHarness::new("custom-inputs");
    set_in_entry(
        &h,
        "inputs",
        serde_json::json!({"primary": "rolling", "secondary": "release"}),
    );
    set_in_entry(
        &h,
        "fallback/order",
        serde_json::json!(["primary", "secondary", "last_known_good"]),
    );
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
            set_in_entry(
                &h,
                "inputs",
                serde_json::json!({"primary": "release", "secondary": "rolling"}),
            );
            set_in_entry(
                &h,
                "fallback/order",
                serde_json::json!(["primary", "last_known_good", "secondary"]),
            );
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
            assert_eq!(
                lock["targets"]["host"]["overrides"]["qutebrowser"]["input"],
                "release"
            );
        } else if rev == "C" {
            assert_eq!(
                lock["targets"]["host"]["overrides"]["qutebrowser"]["input"],
                "rolling"
            );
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
fn update_mirrors_uncommitted_tracked_edits_and_newly_staged_files() {
    let h = TestHarness::new("update-working-tree");
    let head_before = h.git(&["rev-parse", "HEAD"]).trim().to_string();

    // Create and commit a tracked package list without fclones.
    fs::write(h.repo_dir.join("packages.txt"), "qutebrowser\n").unwrap();
    h.git(&["add", "packages.txt"]);
    h.git(&["commit", "-m", "chore: track packages list"]);
    let head_after_base = h.git(&["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(head_before, head_after_base);

    // 1. Modify tracked flake.nix (switch to auto) and packages.txt (add fclones) WITHOUT committing.
    set_in_entry(
        &h,
        "packages",
        serde_json::json!({"mode": "auto", "exclude": []}),
    );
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
        report["targets"]["host"]["activeOverrides"]["fclones"].is_object(),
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
fn machine_failures_abort_instead_of_choosing_a_fallback() {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/nix-output");
    for (script, expected) in [
        (
            format!("cat '{fixtures}/daemon-unreachable.stderr' >&2; exit 1"),
            "cannot connect to socket",
        ),
        (
            format!("cat '{fixtures}/disk-full.stderr' >&2; exit 1"),
            "database or disk is full",
        ),
        ("kill -9 $$".to_owned(), "did not run to completion"),
    ] {
        let h = TestHarness::new("machine-failure");
        h.set_next_flake_lock("rev-M", "sha256-hash-M=", "other-M");
        h.set_state("primary-dry-run", &script);
        let locks = (h.read_flake_lock(), h.read_nfu_lock());

        let stderr = failure(h.run_nfu(&["update"]), 3);

        assert!(stderr.contains(expected), "{stderr}");
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks, "{script}");
    }
}

#[test]
fn recovered_downloads_do_not_stop_update_or_build() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/nix-output/retry-recovered-multi-line.stderr"
    );
    let h = TestHarness::new("recovered-download");
    h.set_next_flake_lock("rev-R", "sha256-hash-R=", "other-R");
    // Only the warning: the fake nix prints its own build plan.
    h.set_state(
        "primary-dry-run",
        &format!("sed '/will be built:$/,$d' '{fixture}' >&2\n"),
    );

    success(h.run_nfu(&["update"]));
    success(h.run_nfu(&["build"]));

    assert!(h.read_flake_lock().contains("rev-R"));
    assert_eq!(history_records(&h).len(), 1);
}

#[test]
fn update_reports_pending_build_validation() {
    let h = TestHarness::new("plan-local-build-stable");
    set_in_entry(&h, "packages/include", serde_json::json!(["firefox"]));
    set_in_entry(&h, "packages/policy/firefox/allowLocalBuild", true.into());
    h.git(&["add", "flake.nix"]);
    h.git(&["commit", "-m", "chore: allow local build for firefox"]);

    // 1. Primary cache miss with allowLocalBuild = true plans local build on primary with notice.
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
        report["targets"]["host"]["activeOverrides"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
    );
    assert_eq!(
        report["targets"]["host"]["plannedLocalBuilds"],
        serde_json::json!(["firefox"])
    );
    write_stable_override(&h, "firefox");
    let pending = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(
        pending["targets"]["host"]["plannedLocalBuilds"],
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
    assert_eq!(
        recovered["targets"]["host"]["plannedLocalBuilds"],
        serde_json::json!([])
    );
    let why = removal_reason(&recovered, "firefox");
    assert!(why.to_lowercase().contains("probe"), "{why}");

    // 2. Secondary cache miss rejects local build even when allowLocalBuild = true.
    h.set_state("rule-rev-LB:primary", "eval-fail");
    h.set_state("rule-rev-LB:stable", "cache-miss");
    let out_sec = h.run_nfu(&["update", "--dry-run", "--json"]);
    assert!(!out_sec.status.success());
    let stderr = String::from_utf8_lossy(&out_sec.stderr);
    assert!(stderr.contains("requires local build"), "{stderr}");
}

#[test]
fn update_refuses_an_override_that_rebuilds_a_dependent_package() {
    let h = TestHarness::new("override-rebuilds-dependent");
    set_in_entry(
        &h,
        "packages/include",
        serde_json::json!(["hello", "qutebrowser"]),
    );
    h.git(&["commit", "-am", "test: manage a dependent package"]);
    h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");
    h.set_state("rule-rev-A:primary", "cache-miss");
    // With the override of qutebrowser applied, hello would be built.
    h.set_state(
        "override-dry-run",
        r#"case "$all_args" in *.pkgs.hello*)
  echo "these 1 derivations will be built:" >&2
  echo "  /nix/store/66666666666666666666666666666666-hello.drv" >&2
  exit 0
esac
"#,
    );
    let locks = (h.read_flake_lock(), h.read_nfu_lock());

    for args in [&["update", "--dry-run"][..], &["update"]] {
        let stderr = failure(h.run_nfu(args), 4);
        assert!(
            stderr.contains(
                "package 'hello' would need a local build with the override of 'qutebrowser' (nixpkgs-stable) applied (hello)"
            ),
            "{stderr}"
        );
        assert!(
            stderr.contains(
                "set allowLocalBuild for 'hello', or stop managing 'hello' or 'qutebrowser'"
            ),
            "{stderr}"
        );
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
    }

    // A later `build` step lets `build` compile the primary package.
    set_in_entry(
        &h,
        "fallback/order",
        serde_json::json!(["primary", "secondary", "build"]),
    );
    h.git(&["commit", "-am", "test: allow builds"]);
    let report = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(
        report["targets"]["host"]["activeOverrides"]
            .as_object()
            .unwrap()
            .len(),
        1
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

#[test]
fn update_locked_rejects_missing_secondary_input_without_mutating_locks() {
    let h = TestHarness::new("missing-secondary");
    set_in_entry(&h, "inputs/secondary", "absent".into());
    h.set_state("rule-rev-init:primary", "cache-miss");

    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out.status.code(), Some(4));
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
    set_in_entry(&h, "packages/include", serde_json::json!(["editor"]));
    set_in_entry(&h, "packages/policy/editor/checkAttr", "check".into());
    h.set_state("rule-check-primary", "cache-miss");
    h.set_state("fail-secondary-editor-drv", "1");

    // 1. Secondary fails {base}.drvPath evaluation even though `check` succeeds -> exit 1, locks untouched.
    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out_fail = h.run_nfu(&["update", "--locked", "--json"]);
    assert_eq!(out_fail.status.code(), Some(4));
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
        report["targets"]["host"]["activeOverrides"]["editor"]["input"],
        "nixpkgs-stable"
    );
    h.clear_state("rule-check-primary");
    success(h.run_nfu(&["build", "--json"]));
    let history_raw = fs::read_to_string(h.repo_dir.join(".git/nfu/history.jsonl")).unwrap();
    let record: serde_json::Value = serde_json::from_str(history_raw.trim()).unwrap();
    assert_eq!(record["packages"]["editor"]["source"], "input");
    assert!(record["packages"]["editor"]["locked"].is_object());
    assert!(record["packages"]["editor"]["version"] == "");
}

#[test]
fn a_repository_without_commits_is_named_as_the_problem() {
    let h = TestHarness::new("unborn-repository");
    fs::remove_dir_all(h.repo_dir.join(".git")).unwrap();
    h.git(&["init", "-b", "main"]);
    h.git(&["add", "."]);
    for command in ["update", "build"] {
        let stderr = json_failure(h.run_nfu(&[command, "--json"]), 1);
        assert!(
            stderr.contains("the repository has no commits yet; commit the flake first"),
            "{command}: {stderr}"
        );
    }
}

#[test]
fn an_input_that_keeps_nix_from_writing_the_lock_fails_the_update() {
    let h = TestHarness::new("unlocked-input");
    h.set_state(
        "update-stderr",
        include_str!("../fixtures/nix-output/unlocked-input-2.36.stderr"),
    );
    let before = (h.read_flake_lock(), h.read_nfu_lock());

    for args in [
        vec!["update", "--json"],
        vec!["update", "--dry-run", "--json"],
    ] {
        let stderr = json_failure(h.run_nfu(&args), 1);
        assert!(
            stderr.contains(
                "Nix did not write flake.lock, because the input 'git+file:///fixture/b' is not \
                 locked"
            ) && stderr.contains("commit them there")
                && stderr.contains("--input"),
            "{stderr}"
        );
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), before);
        let log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
        let dirty: Vec<_> = log
            .lines()
            .filter(|line| line.ends_with("is dirty"))
            .collect();
        assert_eq!(dirty, ["warning: Git tree '/fixture/b' is dirty"], "{log}");
    }

    // Without a refresh there is nothing for Nix to write.
    h.clear_state("nix-calls");
    json_success(h.run_nfu(&["update", "--locked", "--json"]));
    assert!(
        nix_calls(&h)
            .iter()
            .all(|call| !call.starts_with("flake update"))
    );
}

#[test]
fn a_package_without_identity_is_explained_by_the_target() {
    let h = TestHarness::new("unidentified-package");
    set_in_entry(&h, "packages", serde_json::json!({"mode": "auto"}));
    h.set_state(
        "partial-discovery",
        r#"[{"attr":null,"checkAttr":null,"stage":"home.packages"}]"#,
    );
    let target_calls = || {
        nix_calls(&h)
            .iter()
            .filter(|call| call.ends_with("--apply x: builtins.seq x.drvPath true"))
            .count()
    };
    let log = h.repo_dir.join(".git/nfu/last-failure.log");

    for command in ["update", "build"] {
        h.set_state(
            "target-eval-stderr",
            "error:\n       \u{2026} while evaluating the target\n\n       error: 'thefuck' has been removed\n",
        );
        h.clear_state("nix-calls");
        let stderr = json_failure(h.run_nfu(&[command, "--json"]), 1);
        assert!(
            stderr.contains("package identity is unknown: error: 'thefuck' has been removed; ")
                && stderr.contains("list the packages in packages.include"),
            "{command}: {stderr}"
        );
        assert!(
            fs::read_to_string(&log)
                .unwrap()
                .contains("while evaluating the target"),
            "{command}"
        );
        assert_eq!(target_calls(), 1, "{command}");

        h.clear_state("target-eval-stderr");
        h.clear_state("nix-calls");
        let stderr = json_failure(h.run_nfu(&[command, "--json"]), 1);
        assert!(
            stderr.contains("package identity is unknown; if one of the packages"),
            "{command}: {stderr}"
        );
        assert_eq!(target_calls(), 1, "{command}");
    }

    h.clear_state("partial-discovery");
    h.clear_state("nix-calls");
    json_success(h.run_nfu(&["update", "--json"]));
    json_success(h.run_nfu(&["build", "--json"]));
    assert_eq!(target_calls(), 0);
}

#[test]
fn update_requires_package_coverage_before_promoting_or_saving_preview() {
    let h = TestHarness::new("update-discovery-coverage");
    set_in_entry(&h, "packages", serde_json::json!({"mode": "auto"}));
    set_in_entry(
        &h,
        "fallback/order",
        serde_json::json!(["primary", "secondary"]),
    );
    write_stable_override(&h, "qutebrowser");
    json_success(h.run_nfu(&["build", "--json"]));
    let before = (
        h.read_flake_lock(),
        h.read_nfu_lock(),
        fs::read(history_path(&h)).unwrap(),
    );
    let known = r#"[{"attr":"qutebrowser","checkAttr":"qutebrowser","stage":"meta.position"}]"#;
    let unknown = r#"[{"attr":"qutebrowser","checkAttr":"qutebrowser","stage":"meta.position"},
        {"attr":null,"checkAttr":null,"stage":"home-manager.users"}]"#;
    for flags in [
        vec!["--locked"],
        vec!["--locked", "--dry-run"],
        vec!["--dry-run"],
        vec![],
    ] {
        let mut args = vec!["update", "--json"];
        args.extend(flags);
        for (flag, cause, pending) in [
            ("fail-baseline-policy", "baseline policy unavailable", known),
            (
                "fail-baseline-discovery",
                "baseline discovery unavailable",
                known,
            ),
            (
                "fail-candidate-discovery",
                "candidate discovery unavailable",
                known,
            ),
            ("", "home-manager.users", unknown),
        ] {
            h.set_state("partial-discovery", pending);
            if !flag.is_empty() {
                h.set_state(flag, "1");
            }
            let stderr = run_failure(&h, &args, 1);
            assert!(
                stderr.contains("host") && stderr.contains(cause),
                "{stderr}"
            );
            if flag.starts_with("fail-baseline") {
                assert!(
                    stderr.contains("meta.position") && stderr.contains("qutebrowser"),
                    "{stderr}"
                );
            }
            assert_eq!(
                (
                    h.read_flake_lock(),
                    h.read_nfu_lock(),
                    fs::read(history_path(&h)).unwrap()
                ),
                before
            );
            assert!(!h.repo_dir.join(".git/nfu/preview.json").exists());
            if !flag.is_empty() {
                h.clear_state(flag);
            }
        }
    }

    h.set_state("partial-discovery", known);
    h.set_state("rule-rev-init:primary", "cache-miss");
    let preview = json_success(h.run_nfu(&["update", "--locked", "--dry-run", "--json"]));
    assert_eq!(
        preview["targets"]["host"]["activeOverrides"]["qutebrowser"]["input"],
        "nixpkgs-stable"
    );
    assert_eq!(h.read_nfu_lock(), before.1);
    let prepared = json_success(h.run_nfu(&["update", "--locked", "--json"]));
    assert_eq!(
        prepared["targets"]["host"]["transitions"][0]["kind"],
        "kept"
    );

    // Changing the policy excludes the pending package from automatic discovery.
    h.clear_state("partial-discovery");
    set_in_entry(&h, "packages/exclude", serde_json::json!(["qutebrowser"]));
    let excluded = json_success(h.run_nfu(&["update", "--locked", "--json"]));
    assert_eq!(
        removal_reason(&excluded, "qutebrowser"),
        "override removed (not in managed package list)"
    );
    assert_eq!(fs::read(history_path(&h)).unwrap(), before.2);
}

#[test]
fn update_locked_reports_accurate_removed_override_reasons() {
    let h = TestHarness::new("removed-override-reasons");
    let original = read_output(&h);
    let restore = || rewrite_output(&h, |output| output.clone_from(&original));
    let seeded_lock = stable_override_bytes("qutebrowser");

    // 1. fallback.enable = false -> "override removed (fallback disabled)"
    fs::write(h.repo_dir.join("nfu.lock"), &seeded_lock).unwrap();
    set_in_entry(&h, "fallback/enable", false.into());
    let out_disabled = h.run_nfu(&["update", "--locked", "--json"]);
    assert!(
        out_disabled.status.success(),
        "{}",
        String::from_utf8_lossy(&out_disabled.stderr)
    );
    let json_disabled: serde_json::Value = serde_json::from_slice(&out_disabled.stdout).unwrap();
    assert_eq!(
        json_disabled["targets"]["host"]["transitions"][0]["kind"],
        "removed"
    );
    assert_eq!(
        json_disabled["targets"]["host"]["transitions"][0]["to"],
        "primary"
    );
    assert_eq!(
        json_disabled["targets"]["host"]["transitions"][0]["reason"],
        "override removed (fallback disabled)"
    );

    // 2. Removed from packages.include -> "override removed (not in managed package list)"
    fs::write(h.repo_dir.join("nfu.lock"), &seeded_lock).unwrap();
    restore();
    set_in_entry(&h, "packages/include", serde_json::json!([]));
    let out_unmanaged = h.run_nfu(&["update", "--locked", "--json"]);
    assert!(
        out_unmanaged.status.success(),
        "{}",
        String::from_utf8_lossy(&out_unmanaged.stderr)
    );
    let json_unmanaged: serde_json::Value = serde_json::from_slice(&out_unmanaged.stdout).unwrap();
    assert_eq!(
        json_unmanaged["targets"]["host"]["transitions"][0]["kind"],
        "removed"
    );
    assert_eq!(
        json_unmanaged["targets"]["host"]["transitions"][0]["to"],
        "primary"
    );
    assert_eq!(
        json_unmanaged["targets"]["host"]["transitions"][0]["reason"],
        "override removed (not in managed package list)"
    );

    // 3. Managed package passes the primary cache probe.
    fs::write(h.repo_dir.join("nfu.lock"), &seeded_lock).unwrap();
    restore();
    let out_recovered = h.run_nfu(&["update", "--locked", "--json"]);
    assert!(
        out_recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&out_recovered.stderr)
    );
    let json_recovered: serde_json::Value = serde_json::from_slice(&out_recovered.stdout).unwrap();
    assert_eq!(
        json_recovered["targets"]["host"]["transitions"][0]["kind"],
        "removed"
    );
    assert_eq!(
        json_recovered["targets"]["host"]["transitions"][0]["to"],
        "primary"
    );
    assert!(
        removal_reason(&json_recovered, "qutebrowser")
            .to_lowercase()
            .contains("probe")
    );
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
    set_in_entry(&h, "inputs/primary", "dep".into());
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
        calls
            .iter()
            .any(|call| call == "flake update --option warn-dirty true -- dep"),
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
fn update_prepares_stable_override_and_keeps_other_targets() {
    let h = TestHarness::new("prepare-stable-scoped");
    let existing = serde_json::json!({
        "version": 1,
        "targets": {"laptop": {"primary": "laptop-primary", "overrides": {"foo": {
            "source": "input", "input": "nixpkgs-stable", "reason": "cache-miss", "detail": ""
        }}}},
    });
    fs::write(
        h.repo_dir.join("nfu.lock"),
        serde_json::to_string_pretty(&existing).unwrap(),
    )
    .unwrap();
    set_in_entry(&h, "packages/include", serde_json::json!(["firefox"]));
    add_target(&h, "laptop");
    h.git(&["add", "flake.nix", "nfu.lock"]);
    h.set_next_flake_lock("rev-firefox", "sha256-firefox=", "other-init");
    h.set_state("rule-rev-firefox:primary", "cache-miss");

    let report = json_success(h.run_nfu(&["update", "--target", "host", "--json"]));
    let lock: serde_json::Value = serde_json::from_str(&h.read_nfu_lock()).unwrap();
    let firefox = &lock["targets"]["host"]["overrides"]["firefox"];
    assert_eq!(firefox["source"], "input");
    assert_eq!(firefox["input"], "nixpkgs-stable");
    assert_eq!(lock["targets"]["host"]["primary"], "nixpkgs");
    assert_eq!(
        report["targets"]["host"]["activeOverrides"]["firefox"],
        *firefox
    );
    assert_eq!(lock["targets"]["laptop"], existing["targets"]["laptop"]);
    assert!(lock.get("overrides").is_none());
}

#[test]
fn update_rewrites_a_lock_in_which_only_the_primary_is_out_of_date() {
    // `--locked` resolves from scratch, a plain update reuses its saved checks.
    for args in [&["update", "--json"][..], &["update", "--locked", "--json"]] {
        let h = TestHarness::new("primary-only");
        h.set_next_flake_lock("rev-primary", "sha256-primary=", "other-init");
        h.set_state("rule-rev-primary:primary", "cache-miss");
        success(h.run_nfu(&["update"]));
        let written = h.read_nfu_lock();
        assert!(written.contains(r#""primary": "nixpkgs""#), "{written}");
        let stale = written.replace(r#""primary": "nixpkgs""#, r#""primary": "stale""#);
        fs::write(h.repo_dir.join("nfu.lock"), stale).unwrap();

        let report = json_success(h.run_nfu(args));
        assert_eq!(report["nfuLockChanged"], true, "{args:?}: {report}");
        assert_eq!(h.read_nfu_lock(), written, "{args:?}");
    }
}

#[test]
fn update_records_the_primary_that_a_module_sets() {
    let h = TestHarness::new("module-primary");
    leave_policy_to_the_module(&h);
    let mut spec = module_spec();
    spec["inputs"] = serde_json::json!({"primary": "other", "secondary": "nixpkgs-stable"});
    spec["packages"]["include"] = serde_json::json!(["qutebrowser"]);
    h.answer_nix_calls_with("_internal.spec", &spec.to_string());
    h.set_next_flake_lock("rev-module", "sha256-module=", "other-module");
    h.set_state("rule-rev-module:primary", "cache-miss");
    success(h.run_nfu(&["update"]));
    let lock: serde_json::Value = serde_json::from_str(&h.read_nfu_lock()).unwrap();
    assert_eq!(lock["targets"]["host"]["primary"], "other", "{lock}");
    assert_eq!(
        lock["targets"]["host"]["overrides"]["qutebrowser"]["input"],
        "nixpkgs-stable"
    );

    // The default of an entry is nixpkgs, and no override uses `other`.
    success(h.run_nfu(&["rollback", "--input", "other"]));
    assert!(h.read_flake_lock().contains("\"rev\": \"other-init\""));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
}

#[test]
fn an_enabled_module_is_the_only_policy_source() {
    let h = TestHarness::new("module-only");
    leave_policy_to_the_module(&h);
    let mut spec = module_spec();
    spec["inputs"]["secondary"] = "nixpkgs-stable".into();
    spec["fallback"]["order"] = serde_json::json!(["primary", "secondary"]);
    spec["packages"]["include"] = serde_json::json!(["qutebrowser"]);
    h.answer_nix_calls_with("_internal.spec", &spec.to_string());
    h.set_next_flake_lock("rev-module", "sha256-module=", "other-module");
    h.set_state("rule-rev-module:primary", "cache-miss");

    let out = h.run_nfu(&["update", "-v"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    success(out);
    assert!(stderr.contains("policy from programs.nfu"), "{stderr}");
    assert!(h.read_nfu_lock().contains("nixpkgs-stable"));

    let out = h.run_nfu(&["build", "-v"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    success(out);
    assert!(stderr.contains("policy from programs.nfu"), "{stderr}");
}

#[test]
fn an_entry_with_policy_is_refused_next_to_an_enabled_module() {
    let h = TestHarness::new("two-policy-sources");
    h.answer_nix_calls_with("_internal.spec", &module_spec().to_string());
    let locks = (h.read_flake_lock(), h.read_nfu_lock());
    for command in ["update", "build"] {
        let stderr = failure(h.run_nfu(&[command]), 1);
        for part in [
            "programs.nfu",
            "nfu.targets.host",
            "sets inputs, fallback, packages",
        ] {
            assert!(stderr.contains(part), "{command}: {stderr}");
        }
    }
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);

    // A single policy key is enough.
    leave_policy_to_the_module(&h);
    set_in_entry(&h, "buildCommand", "nom".into());
    let stderr = failure(h.run_nfu(&["update"]), 1);
    assert!(stderr.contains("sets buildCommand"), "{stderr}");
}

/// What Nix says about a mistake in the configuration can read like a module
/// that is not there. Taken for one, it would drop the overrides.
#[test]
fn an_error_in_the_module_policy_is_not_a_missing_module() {
    let h = TestHarness::new("module-policy-error");
    leave_policy_to_the_module(&h);
    write_stable_override(&h, "qutebrowser");
    let locks = (h.read_flake_lock(), h.read_nfu_lock());
    for error in [
        "attribute 'nfu' missing",
        "attribute 'programs' missing",
        "attribute '_internal' missing",
        "flake 'path:/other' does not provide attribute 'packages.x'",
    ] {
        h.set_state("module-spec-error", &format!("error: {error}\n"));
        for args in [&["update"][..], &["update", "--locked"], &["build"]] {
            let stderr = failure(h.run_nfu(args), 1);
            assert!(stderr.contains(error), "{args:?}: {stderr}");
            assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks, "{args:?}");
        }
    }
}

#[test]
fn a_disabled_module_leaves_the_policy_to_the_entry() {
    let h = TestHarness::new("module-disabled");
    h.answer_nix_calls_with("_internal.spec", "null");
    let out = h.run_nfu(&["update", "-v"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    success(out);
    assert!(stderr.contains("policy from nfu.targets"), "{stderr}");
}

#[test]
fn an_empty_include_list_of_the_module_is_reported_as_such() {
    let h = TestHarness::new("module-empty");
    leave_policy_to_the_module(&h);
    h.answer_nix_calls_with("_internal.spec", &module_spec().to_string());
    let stdout = success(h.run_nfu(&["update"]));
    assert!(stdout.contains("programs.nfu.packages.include"), "{stdout}");
}

#[test]
fn a_module_spec_that_cannot_be_used_stops_the_run() {
    let mut other_target = module_spec();
    other_target["target"] = "laptop".into();
    let other_version = serde_json::json!({
        "version": 1, "enable": true, "inputs": {}, "fallback": {}, "packages": {}
    });
    for (spec, problem) in [
        (other_target, r#"set programs.nfu.target = "host""#),
        (other_version, "nix flake update nfu"),
    ] {
        let h = TestHarness::new("module-unusable");
        leave_policy_to_the_module(&h);
        h.answer_nix_calls_with("_internal.spec", &spec.to_string());
        let locks = (h.read_flake_lock(), h.read_nfu_lock());
        for command in ["update", "build"] {
            let stderr = failure(h.run_nfu(&[command]), 1);
            assert!(stderr.contains(problem), "{command}: {stderr}");
        }
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
    }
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

#[test]
fn update_rejects_concurrent_base_changes() {
    verify_concurrent_base_changes("update", "pause-update");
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
    let missing = json_failure(h.run_nfu(&["update", "--locked", "--json"]), 1);
    assert!(
        missing.contains("flake.lock") && missing.contains("nfu update"),
        "{missing}"
    );
    assert!(!h.repo_dir.join("flake.lock").exists());
    assert_eq!(h.read_nfu_lock(), nfu_lock);
}

#[test]
fn update_explains_missing_secondary_and_continues() {
    for (setting, expected) in [
        (serde_json::Value::Null, "not configured"),
        ("missing-stable".into(), "missing-stable"),
    ] {
        let h = TestHarness::new("secondary-not-available");
        set_in_entry(&h, "inputs/secondary", setting);
        set_in_entry(
            &h,
            "fallback/order",
            serde_json::json!(["primary", "secondary", "build"]),
        );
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
    set_in_entry(&h, "packages/include", serde_json::json!(["firefox"]));
    h.set_next_flake_lock("rev-secondary", "sha256-secondary=", "other-secondary");
    h.set_state("rule-rev-secondary:primary", "cache-miss");
    h.set_state("rule-rev-secondary:stable", "cache-miss");
    let locks = (h.read_flake_lock(), h.read_nfu_lock());
    let miss = json_failure(h.run_nfu(&["update", "--json"]), 4);
    assert!(
        miss.contains("nixpkgs-stable")
            && (miss.contains("cache miss") || miss.contains("requires local build")),
        "{miss}"
    );
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);

    h.clear_state("rule-rev-secondary:stable");
    h.set_state("secondary-network-error", "1");
    let network = json_failure(h.run_nfu(&["update", "--json"]), 3);
    assert!(
        network.contains("network") && network.contains("nixpkgs-stable"),
        "{network}"
    );
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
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
    let detail = json["targets"]["host"]["transitions"][0]["reason"]
        .as_str()
        .unwrap();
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
fn update_after_build_does_not_invalidate_nfu_lock_with_history_counts() {
    let h = TestHarness::new("no-self-invalidation-loop");
    h.set_state("rule-rev-init:primary", "cache-miss");

    // 1. First update opens secondary because there is no prior primary history.
    let first = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(first["targets"]["host"]["transitions"][0]["kind"], "opened");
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

/// A second NixOS target, with the policy of `host`.
fn add_target(h: &TestHarness, name: &str) {
    rewrite_output(h, |output| {
        let mut entry = output["targets"]["host"].clone();
        entry["attr"] = format!("nixosConfigurations.{name}").into();
        entry["checks"] = false.into();
        output["targets"][name] = entry;
    });
}

fn add_second_target(h: &TestHarness) {
    add_target(h, "other");
    h.git(&["commit", "-am", "test: two targets"]);
}

/// Shell for a probe knob: only the probes of `target` run `body`.
fn only_for(target: &str, body: &str) -> String {
    format!("if [ \"$TARGET_BLOCK\" = {target} ]; then {body}; fi\n")
}

const NEEDS_A_BUILD: &str = "echo 'these 1 derivations will be built:' >&2; \
    echo '  /nix/store/22222222222222222222222222222222-qutebrowser-3.7.0.drv' >&2; exit 0";

fn lock_targets(raw: &str) -> Vec<String> {
    let lock: serde_json::Value = serde_json::from_str(raw).unwrap();
    lock["targets"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

/// An override of a target that `nfu.targets` no longer has, and one of `other`.
fn seed_two_entries(h: &TestHarness) {
    let entry: serde_json::Value =
        serde_json::from_str(&stable_override_bytes("qutebrowser")).unwrap();
    let entry = entry["targets"]["host"].clone();
    let lock = serde_json::json!({"version": 1, "targets": {"gone": entry, "other": entry}});
    fs::write(
        h.repo_dir.join("nfu.lock"),
        serde_json::to_string_pretty(&lock).unwrap(),
    )
    .unwrap();
}

#[test]
fn update_without_target_resolves_every_target_into_one_pair() {
    let h = TestHarness::new("all-targets");
    add_second_target(&h);
    seed_two_entries(&h);
    h.set_next_flake_lock("rev-B", "sha256-B=", "other-B");
    h.set_state("primary-dry-run", &only_for("other", NEEDS_A_BUILD));

    let preview = json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
    h.clear_state("nix-calls");
    let report = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(report["previewReused"], true);
    assert_eq!(report["targets"], preview["targets"]);
    let checked: Vec<&String> = report["targets"].as_object().unwrap().keys().collect();
    assert_eq!(checked, ["host", "other"]);
    assert_eq!(report["flakeLockChanged"], true);
    assert_eq!(
        report["targets"]["host"]["activeOverrides"],
        serde_json::json!({})
    );
    assert_eq!(
        report["targets"]["other"]["activeOverrides"]["qutebrowser"]["input"],
        "nixpkgs-stable"
    );
    // The removed target is gone, and a target without overrides has no entry.
    assert_eq!(lock_targets(&h.read_nfu_lock()), ["other"]);

    // The inputs are refreshed once, however many targets there are.
    h.set_next_flake_lock("rev-C", "sha256-C=", "other-C");
    h.clear_state("nix-calls");
    json_success(h.run_nfu(&["update", "--json"]));
    let updates = nix_calls(&h)
        .iter()
        .filter(|call| call.starts_with("flake update"))
        .count();
    assert_eq!(updates, 1);

    // With nothing changed, `host` needs no evaluation and `other` only probes
    // its override again.
    h.clear_state("nix-calls");
    let again = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(again["nfuLockChanged"], false);
    let calls = nix_calls(&h);
    assert!(
        calls
            .iter()
            .all(|call| !call.contains("nixosConfigurations.host")),
        "{calls:?}"
    );

    let human = success(h.run_nfu(&["update", "--locked"]));
    assert!(
        human.contains("targets: host, other") && human.contains("Target other"),
        "{human}"
    );
}

#[test]
fn update_writes_nothing_when_a_later_target_fails() {
    let h = TestHarness::new("all-targets-fail");
    add_second_target(&h);
    h.set_next_flake_lock("rev-B", "sha256-B=", "other-B");
    // `host` gets an override, then nothing can provide the package of `other`.
    h.set_state("rule-rev-B:primary", "cache-miss");
    let broken = only_for("other", NEEDS_A_BUILD);
    h.set_state("primary-dry-run", &broken);
    h.set_state("override-dry-run", &broken);
    let before = (h.read_flake_lock(), h.read_nfu_lock());

    for args in [
        ["update", "--json"].as_slice(),
        &["update", "--dry-run", "--json"],
    ] {
        h.clear_state("nix-calls");
        let stderr = json_failure(h.run_nfu(args), 4);
        assert!(stderr.contains("target 'other':"), "{stderr}");
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), before);
        assert!(!h.repo_dir.join(".git/nfu/preview.json").exists());
        // `host` had already been resolved and checked.
        assert!(
            nix_calls(&h).iter().any(|call| {
                call.starts_with("build --dry-run") && call.ends_with(SYSTEM_INSTALLABLE)
            }),
            "{:?}",
            nix_calls(&h)
        );
    }
}

#[test]
fn update_with_target_keeps_the_others_and_lists_them() {
    let h = TestHarness::new("one-of-two");
    add_second_target(&h);
    seed_two_entries(&h);
    let seeded = h.read_nfu_lock();
    let seeded: serde_json::Value = serde_json::from_str(&seeded).unwrap();
    let rechecked_note = |report: &serde_json::Value| {
        report["notes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|note| note.as_str())
            .find(|note| note.contains("not rechecked"))
            .map(str::to_owned)
    };

    // Unchanged pins: the other targets are as valid as before.
    let same = json_success(h.run_nfu(&["update", "--target", "host", "--locked", "--json"]));
    assert_eq!(rechecked_note(&same), None);

    h.set_next_flake_lock("rev-B", "sha256-B=", "other-B");
    let report = json_success(h.run_nfu(&["update", "--target", "host", "--json"]));
    let note = rechecked_note(&report).expect("a note about the other target");
    assert!(note.contains(": other. "), "{note}");
    let lock: serde_json::Value = serde_json::from_str(&h.read_nfu_lock()).unwrap();
    assert_eq!(lock, seeded);
}

#[test]
fn a_file_staged_despite_gitignore_reaches_the_worktree() {
    let h = TestHarness::new("update-force-added");
    fs::write(h.repo_dir.join(".gitignore"), "staged-module.nix\n").unwrap();
    h.git(&["add", ".gitignore"]);
    h.git(&["commit", "-m", "chore: ignore a file"]);
    fs::write(h.repo_dir.join("staged-module.nix"), "staged-content").unwrap();
    h.git(&["add", "-f", "staged-module.nix"]);
    // The fake fails unless the worktree has the file and tracks it.
    h.set_state("inspect-staged", "1");
    success(h.run_nfu(&["update"]));

    // An ignored lock that the user never staged is still refused: Nix would
    // not see it in the checkout.
    fs::write(h.repo_dir.join(".gitignore"), "nfu.lock\n").unwrap();
    h.git(&["rm", "--cached", "nfu.lock"]);
    h.git(&["commit", "-am", "chore: ignore the override lock"]);
    let stderr = run_failure(&h, &["update"], 1);
    assert!(stderr.contains("ignored"), "{stderr}");
}
