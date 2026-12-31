use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

use super::harness::{
    FIXTURE_OUT_PATH, SYSTEM_INSTALLABLE, TestHarness, archive_fixture, failure, history_path,
    history_records, json_failure, json_success, make_flake_lock, nix_calls, pause_at,
    rewrite_config, stable_override_bytes, success, target_realizations, write_stable_override,
};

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
    assert_eq!(primary[0]["primaryLocked"]["rev"], "rev-A");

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
fn damaged_history_lines_are_skipped_kept_and_reported() {
    let h = TestHarness::new("history-damaged");
    success(h.run_nfu(&["build"]));
    let history_path = history_path(&h);
    let good = fs::read_to_string(&history_path).unwrap();
    assert!(!String::from_utf8_lossy(&h.run_nfu(&["status"]).stderr).contains("warning:"));
    // A garbled line, a version from another nfu, a missing field and a write
    // that was cut short.
    let damaged = format!(
        "garbage\n{}{}{{\"schemaVersion\":1}}\n{{\"schemaVersion\":1,",
        good.replace("\"schemaVersion\":1", "\"schemaVersion\":2"),
        good,
    );
    fs::write(&history_path, &damaged).unwrap();

    let out = h.run_nfu(&["status", "--json"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(json_success(out)["lockPairStatus"], "validated");
    assert_eq!(stderr.matches("warning:").count(), 1, "{stderr}");
    for expected in [
        "skipped 4 unreadable line(s)",
        "history.jsonl",
        "(line 1, 2, 4, 5)",
        "first: expected value.",
        "last_known_good may miss a build",
        "Delete those lines to silence this warning",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }
    assert_eq!(fs::read_to_string(&history_path).unwrap(), damaged);

    // The build appends on a new line and leaves what was there.
    let out = h.run_nfu(&["build", "--json"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    json_success(out);
    assert_eq!(
        stderr.matches("skipped 4 unreadable").count(),
        1,
        "{stderr}"
    );
    let after = fs::read_to_string(&history_path).unwrap();
    let appended = after
        .strip_prefix(&format!("{damaged}\n"))
        .unwrap_or_else(|| panic!("history was rewritten: {after}"));
    serde_json::from_str::<serde_json::Value>(appended).unwrap();

    // A command that reads the history and then fails reports them too.
    h.set_next_flake_lock("rev-H", "sha256-hash-H=", "other-H");
    h.set_state("rule-rev-H:primary", "cache-miss");
    h.set_state("rule-rev-H:stable", "cache-miss");
    // Neither does the last known good revision.
    h.set_state("rule-rev-H:lkg:rev-init", "cache-miss");
    let stderr = json_failure(h.run_nfu(&["update", "--json"]), 4);
    assert_eq!(
        stderr.matches("skipped 4 unreadable").count(),
        1,
        "{stderr}"
    );

    // As the warning says, deleting the lines silences it.
    let readable: String = fs::read_to_string(&history_path)
        .unwrap()
        .lines()
        .filter(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .is_ok_and(|record| record["schemaVersion"] == 1 && record.get("target").is_some())
        })
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(&history_path, readable).unwrap();
    let out = h.run_nfu(&["status"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    success(out);
    assert!(!stderr.contains("warning:"), "{stderr}");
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
    let override_lock = format!("{}\n", stable_override_bytes("qutebrowser"));
    fs::write(h.repo_dir.join("nfu.lock"), &override_lock).unwrap();
    h.git(&["commit", "-am", "chore: seed removable override"]);

    let nfu_dir = h.repo_dir.join(".git/nfu");
    fs::create_dir_all(&nfu_dir).unwrap();
    let history_path = nfu_dir.join("history.jsonl");
    fs::write(&history_path, b"").unwrap();
    let _restore = RestoreMode(history_path.clone());
    fs::set_permissions(&history_path, fs::Permissions::from_mode(0o444)).unwrap();

    let out = h.run_nfu(&["build", "--json"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(
        h.read_nfu_lock(),
        override_lock,
        "nfu.lock must stay unchanged when history prepare fails"
    );
    assert!(fs::read(&history_path).unwrap().is_empty());
}

#[test]
fn a_record_that_does_not_fit_is_taken_back() {
    let h = TestHarness::new("history-full");
    let history = history_path(&h);
    fs::create_dir_all(history.parent().unwrap()).unwrap();
    // A limit on the size of files stops a write halfway, as a full disk does.
    let limited = |script: &str| {
        h.command("sh")
            .args(["-c", &format!("trap '' XFSZ; ulimit -f 4096; {script}")])
            .env("NFU", env!("CARGO_BIN_EXE_nfu"))
            .env("HISTORY", &history)
            .output()
            .unwrap()
    };
    // Shells differ in the unit of the limit, so find it out. `dd` stops at the
    // first failed write, unlike `tr` on macOS, and `count` is above any limit.
    limited(r#"dd if=/dev/zero of="$HISTORY" bs=1024 count=8192"#);
    let limit = fs::metadata(&history).unwrap().len();
    assert!(limit < 8192 * 1024, "the limit had no effect");
    // A blank line that leaves too little room for a record.
    let earlier = limit - 100;
    fs::write(&history, " ".repeat(earlier as usize)).unwrap();

    let message = failure(limited(r#"exec "$NFU" build"#), 3);
    assert!(message.contains("Run `nfu build` again"), "{message}");
    assert_eq!(fs::metadata(&history).unwrap().len(), earlier);
}

#[test]
fn build_records_what_it_built_when_the_checkout_changes() {
    for (changed, expected) in [
        ("HEAD", "validated"),
        ("flake.lock", "pending"),
        ("nfu.lock", "pending"),
        ("flake.nix", "source-changed"),
    ] {
        let h = TestHarness::new(&format!("build-race-{changed}"));
        let child = pause_at(&h, "build", "block-build");
        let path = h.repo_dir.join(changed);
        match changed {
            "HEAD" => {
                h.git(&["commit", "--allow-empty", "-m", "test: advance HEAD"]);
            }
            "nfu.lock" => write_stable_override(&h, "qutebrowser"),
            _ => {
                let edited = fs::read_to_string(&path).unwrap() + "\n  \n";
                fs::write(&path, edited).unwrap();
            }
        }
        h.set_state("resume-build", "1");
        json_success(child.wait_with_output().unwrap());
        assert_eq!(history_records(&h).len(), 1, "{changed}");
        let status = json_success(h.run_nfu(&["status", "--json"]));
        assert_eq!(status["lockPairStatus"], expected, "{changed}");
    }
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
            let stderr = json_failure(h.run_nfu(&["build", "--json"]), 1);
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
    let stderr = json_failure(h.run_nfu(&["build", "--json"]), 1);
    assert!(
        stderr.contains("new-dep") && stderr.contains("nfu update"),
        "{stderr}"
    );
    assert!(!history_path(&h).exists());
}

#[test]
fn build_validates_each_discovery_issue_before_publishing_outputs() {
    let h = TestHarness::new("build-discovery-coverage");
    rewrite_config(&h, |cfg| {
        cfg.replace("mode = \"explicit\"", "mode = \"auto\"")
            .replace("include = [\"qutebrowser\"]", "include = []")
    });
    write_stable_override(&h, "qutebrowser");
    json_success(h.run_nfu(&["build", "--json", "--out-link", "result"]));
    let link = h.repo_dir.join("result");
    let previous_link = fs::read_link(&link).unwrap();
    let previous_history = fs::read(history_path(&h)).unwrap();
    let locks = (h.read_flake_lock(), h.read_nfu_lock());
    for (second, cause) in [
        (
            r#"{"attr":null,"checkAttr":null,"stage":"home.packages"}"#,
            "home.packages",
        ),
        (
            r#"{"attr":"other","checkAttr":null,"stage":"__nfuCheckAttr"}"#,
            "other",
        ),
    ] {
        h.set_state("partial-discovery", &format!(
            r#"[{{"attr":"qutebrowser","checkAttr":"qutebrowser","stage":"primary drvPath"}},{second}]"#
        ));
        h.clear_state("nix-calls");
        let stderr = json_failure(h.run_nfu(&["build", "--json", "--out-link", "result"]), 1);
        assert!(
            stderr.contains("host") && stderr.contains(cause),
            "{stderr}"
        );
        let calls = nix_calls(&h);
        assert!(
            calls.iter().all(|call| !call.starts_with("build ")
                && !call.starts_with("flake check")
                && !call.starts_with("flake update")),
            "{calls:?}"
        );
        assert_eq!(fs::read_link(&link).unwrap(), previous_link);
        assert_eq!(fs::read(history_path(&h)).unwrap(), previous_history);
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
    }
    h.set_state(
        "partial-discovery",
        r#"[{"attr":"qutebrowser","checkAttr":"qutebrowser","stage":"primary drvPath"}]"#,
    );
    h.clear_state("nix-calls");
    json_success(h.run_nfu(&["build", "--json"]));
    let records = history_records(&h);
    let packages = &records.last().unwrap()["packages"];
    assert_eq!(packages.as_object().unwrap().len(), 2);
    assert_eq!(packages["fclones"]["source"], "primary");
    assert_eq!(packages["qutebrowser"]["source"], "input");
    assert_eq!(packages["qutebrowser"]["version"], "3.6.0");
    assert!(
        nix_calls(&h)
            .iter()
            .all(|call| !call.starts_with("flake update"))
    );
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
}

#[test]
fn build_enforces_binary_only_selections() {
    let h = TestHarness::new("build-binary-firefox");
    rewrite_config(&h, |cfg| cfg.replace("qutebrowser", "firefox"));
    write_stable_override(&h, "firefox");
    let before = (h.read_flake_lock(), h.read_nfu_lock());

    h.set_state("rule-rev-init:stable", "cache-miss");
    let miss = json_failure(h.run_nfu(&["build", "--json"]), 4);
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
    let failed = json_failure(h.run_nfu(&["build", "--json"]), 1);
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
        json_failure(h.run_nfu(&["build", "--json"]), 1);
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
        let keys: Vec<&String> = report.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "action",
                "flakeLockChanged",
                "inputDiffs",
                "nfuLockChanged",
                "notes",
                "phase",
                "previewReused",
                "targets",
            ]
        );
        assert_eq!(report["targets"].as_object().unwrap().len(), 1);
        let target = &report["targets"]["host"];
        assert_eq!(report["action"], "update");
        assert_eq!(report["phase"], phase);
        assert_eq!(report["inputDiffs"].as_array().unwrap().len(), 2);
        assert_eq!(target["transitions"], serde_json::json!([]));
        assert_eq!(target["activeOverrides"], serde_json::json!({}));
        assert_eq!(report["flakeLockChanged"], true);
        assert!(report["nfuLockChanged"].is_boolean());
        assert_eq!(target["plannedLocalBuilds"], serde_json::json!([]));
        assert!(target["notes"].as_array().unwrap().is_empty());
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
    let identity = &receipt["identity"];
    assert_eq!(identity["flakeLockBlake3"], flake_hash);
    // The target has no overrides.
    assert_eq!(
        identity["overridesBlake3"],
        blake3::hash(b"{}").to_hex().to_string()
    );
    assert_eq!(identity["sourceBlake3"].as_str().map(str::len), Some(64));
}
