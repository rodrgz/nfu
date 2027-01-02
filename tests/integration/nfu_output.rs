//! Reading targets and policy from the `nfu` output of the flake.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::harness::{
    READ_OUTPUTS, TestHarness, failure, history_path, json_failure, json_success, nix_calls,
    rewrite_output, run_failure, success, write_stable_override,
};

const PASTE: &str = "nfu.targets = nfu.lib.hosts self;";
const SECRET_URL: &str = "https://alice:MARKER-SECRET@cache.example.org/?token=MARKER-TOKEN";

fn add_other_host(h: &TestHarness) {
    rewrite_output(h, |output| {
        output["targets"]["other"] = serde_json::json!({"attr": "nixosConfigurations.other"});
    });
}

fn locks(h: &TestHarness) -> (String, String) {
    (h.read_flake_lock(), h.read_nfu_lock())
}

/// Overrides of two targets, which a run that takes a flake for one without
/// targets would drop.
fn write_two_targets_lock(h: &TestHarness) {
    let entry = serde_json::json!({"primary": "nixpkgs", "overrides": {
        "qutebrowser": {"source": "input", "input": "nixpkgs-stable", "detail": "", "reason": "cache-miss"},
    }});
    fs::write(
        h.repo_dir.join("nfu.lock"),
        serde_json::to_string_pretty(
            &serde_json::json!({"version": 1, "targets": {"host": entry, "other": entry}}),
        )
        .unwrap(),
    )
    .unwrap();
}

fn assert_no_secret(text: &str) {
    for marker in ["MARKER-SECRET", "MARKER-TOKEN", "alice"] {
        assert!(!text.contains(marker), "leaked {marker}: {text}");
    }
}

fn reads(h: &TestHarness) -> usize {
    let count = nix_calls(h)
        .iter()
        .filter(|call| *call == READ_OUTPUTS)
        .count();
    h.clear_state("nix-calls");
    count
}

#[test]
fn the_output_is_read_once_per_run_and_never_by_rollback() {
    let h = TestHarness::new("output-read-once");
    add_other_host(&h);
    h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");
    json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(reads(&h), 1);
    json_success(h.run_nfu(&["build", "--target", "host", "--json"]));
    assert_eq!(reads(&h), 1);
    json_success(h.run_nfu(&["status", "--target", "host", "--json"]));
    assert_eq!(reads(&h), 1);
    success(h.run_nfu(&["rollback"]));
    assert!(nix_calls(&h).is_empty());
}

#[test]
fn a_flake_without_the_output_is_told_which_line_to_add() {
    let h = TestHarness::new("output-missing");
    fs::write(h.repo_dir.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
    write_two_targets_lock(&h);
    let before = locks(&h);
    for args in [
        &["update"][..],
        &["update", "--locked"],
        &["update", "--dry-run", "--json"],
        &["build"],
        &["status"],
        &["status", "--target", "host", "--json"],
    ] {
        let stderr = run_failure(&h, args, 1);
        assert!(stderr.contains("has no `nfu` output"), "{args:?}: {stderr}");
        assert!(stderr.contains(PASTE), "{args:?}: {stderr}");
        assert_eq!(locks(&h), before, "{args:?}");
    }
}

#[test]
fn a_flake_that_cannot_be_read_never_drops_lock_entries() {
    let h = TestHarness::new("output-broken");
    add_other_host(&h);
    write_two_targets_lock(&h);
    h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");
    let before = locks(&h);
    let commands = [
        &["update"][..],
        &["update", "--dry-run"],
        &["update", "--locked"],
        &["update", "--target", "host"],
        &["build", "--target", "host"],
    ];

    h.set_state("outputs-error", "error: undefined variable 'boom'\n");
    for args in commands {
        let stderr = String::from_utf8_lossy(&h.run_nfu(args).stderr).into_owned();
        assert!(stderr.contains("undefined variable 'boom'"), "{stderr}");
        assert!(
            stderr.contains("could not read the `nfu` output"),
            "{stderr}"
        );
        assert_eq!(locks(&h), before, "{args:?}");
    }
    h.clear_state("outputs-error");

    for (broken, message) in [
        (serde_json::json!({"targets": {}}), "has no target"),
        (serde_json::json!({}), "has no target"),
        (
            serde_json::json!({"targets": {"host": {"atr": "nixosConfigurations.host"}}}),
            "nfu.targets.host.atr",
        ),
    ] {
        rewrite_output(&h, |output| *output = broken);
        for args in commands {
            let stderr = run_failure(&h, args, 1);
            assert!(stderr.contains(message), "{args:?}: {stderr}");
            assert_eq!(locks(&h), before, "{args:?}");
        }
    }
    assert!(!history_path(&h).exists());
}

#[test]
fn a_broken_host_does_not_stop_the_others() {
    let h = TestHarness::new("output-broken-host");
    add_other_host(&h);
    rewrite_output(&h, |output| {
        output["targets"]["host"]
            .as_object_mut()
            .unwrap()
            .remove("checks");
    });
    // Whatever evaluates `other` fails, and so does a check of the whole flake.
    let nix = h.bin_dir.join("nix");
    let fixture = h.bin_dir.join("nix-fixture");
    fs::rename(&nix, &fixture).unwrap();
    fs::write(
        &nix,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *nixosConfigurations.other*|'flake check'*) echo 'error: other is broken' >&2; exit 1 ;;\nesac\nexec '{}' \"$@\"\n",
            fixture.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
    h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");

    let report = json_success(h.run_nfu(&["update", "--target", "host", "--json"]));
    assert!(report["targets"]["host"].is_object(), "{report}");
    json_success(h.run_nfu(&["build", "--target", "host", "--json"]));
    json_success(h.run_nfu(&["status", "--target", "host", "--json"]));
}

#[test]
fn a_leftover_nfu_toml_stops_every_command_but_rollback() {
    for kind in ["file", "directory", "dangling link"] {
        let h = TestHarness::new("output-leftover");
        let leftover = h.repo_dir.join("nfu.toml");
        match kind {
            "file" => fs::write(&leftover, "version = 1\n").unwrap(),
            "directory" => fs::create_dir(&leftover).unwrap(),
            _ => symlink("nowhere", &leftover).unwrap(),
        }
        let before = locks(&h);
        for args in [
            &["init"][..],
            &["init", "--force"],
            &["update"],
            &["update", "--dry-run", "--json"],
            &["build"],
            &["status"],
            &["status", "--json"],
        ] {
            let stderr = run_failure(&h, args, 1);
            for part in [
                "nfu.toml' is no longer read",
                "`nfu.targets` output",
                PASTE,
                "programs.nfu",
                "entry in nfu.targets",
                "delete the file",
                "lock_file",
                "checks is now off by default",
            ] {
                assert!(stderr.contains(part), "{kind} {args:?}: {stderr}");
            }
            assert_eq!(locks(&h), before, "{kind} {args:?}");
        }
        assert!(nix_calls(&h).is_empty());
        // `rollback` takes no configuration, so the file does not stop it.
        write_stable_override(&h, "qutebrowser");
        success(h.run_nfu(&["rollback"]));
        assert_eq!(locks(&h), before, "{kind}");
    }
}

#[test]
fn status_reports_the_locks_when_the_flake_cannot_be_read() {
    let h = TestHarness::new("output-status");
    write_stable_override(&h, "qutebrowser");
    h.set_next_flake_lock("rev-A", "sha256-A=", "other-A");
    json_success(h.run_nfu(&["update", "--json"]));
    json_success(h.run_nfu(&["build", "--json"]));
    write_stable_override(&h, "qutebrowser");
    h.set_state(
        "outputs-error",
        &format!("error: unable to download '{SECRET_URL}'\n"),
    );

    let out = h.run_nfu(&["status", "--json"]);
    assert_no_secret(&String::from_utf8_lossy(&out.stderr));
    let report = json_success(out);
    assert_eq!(report["target"], "host");
    assert_eq!(report["lockPairStatus"], "unknown");
    assert_eq!(report["activeCount"], 1);
    assert!(report["lastSuccessfulBuild"].is_string(), "{report}");
    let error = report["configurationError"].as_str().unwrap();
    assert!(error.contains("unable to download"), "{error}");
    assert_no_secret(&report.to_string());

    let text = success(h.run_nfu(&["status"]));
    for part in [
        "Lock pair: unknown",
        "The configuration could not be read:",
        "unable to download",
        "qutebrowser",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert_no_secret(&text);

    fs::remove_file(h.repo_dir.join("flake.lock")).unwrap();
    assert!(success(h.run_nfu(&["status"])).contains("Lock pair: missing"));

    // Two known targets: the run has to say which one.
    write_two_targets_lock(&h);
    for args in [&["status"][..], &["status", "--json"]] {
        let out = h.run_nfu(args);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(stderr.contains("Pass --target <name>"), "{stderr}");
        assert!(stderr.contains("know host, other"), "{stderr}");
        assert_no_secret(&stderr);
        assert_no_secret(&String::from_utf8_lossy(&out.stdout));
    }
    let report = json_success(h.run_nfu(&["status", "--target", "other", "--json"]));
    assert_eq!(report["target"], "other");
    assert!(report["lastSuccessfulBuild"].is_null(), "{report}");
}

#[test]
fn status_rejects_an_unknown_target_of_a_readable_configuration() {
    let h = TestHarness::new("output-status-unknown");
    write_two_targets_lock(&h);
    let stderr = run_failure(&h, &["status", "--target", "other"], 1);
    assert!(stderr.contains("other"), "{stderr}");
    assert!(!stderr.contains("could not be read"), "{stderr}");
}

#[test]
fn a_secret_in_what_nix_says_about_the_output_is_redacted() {
    let h = TestHarness::new("output-secret");
    let run = |h: &TestHarness| {
        for args in [&["update", "-v"][..], &["update", "--json"], &["build"]] {
            let out = h.run_nfu(args);
            assert!(!out.status.success(), "{args:?}");
            assert_no_secret(&String::from_utf8_lossy(&out.stdout));
            assert_no_secret(&String::from_utf8_lossy(&out.stderr));
        }
        let log = h.repo_dir.join(".git/nfu/last-failure.log");
        if let Ok(log) = fs::read_to_string(log) {
            assert_no_secret(&log);
        }
    };

    h.set_state("outputs-error", &format!("error: bad '{SECRET_URL}'\n"));
    run(&h);
    h.clear_state("outputs-error");

    rewrite_output(&h, |output| {
        output["targets"]["host"]["fallback"]["order"] = SECRET_URL.into();
    });
    run(&h);

    // Nix quotes the source lines around an error.
    rewrite_output(&h, |output| {
        output["targets"]["host"]["fallback"]["order"] = serde_json::json!(["primary"]);
    });
    h.set_state(
        "module-spec-error",
        &format!("error: syntax error\n  7| order = [ \"cache:{SECRET_URL}\" ];\n"),
    );
    run(&h);
    let log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
    assert!(log.contains("order = ["), "{log}");
    h.clear_state("module-spec-error");

    // What Nix prints is not JSON.
    h.answer_nix_calls_with(".#.nfu", &format!("not json {SECRET_URL}"));
    run(&h);
}

#[test]
fn a_saved_preview_is_reused_when_the_checkout_has_no_flake_lock() {
    let h = TestHarness::new("output-preview-no-lock");
    h.git(&["rm", "--quiet", "flake.lock"]);
    h.git(&["commit", "--quiet", "-m", "test: no flake.lock"]);
    h.set_next_flake_lock("rev-planned", "sha256-planned=", "other-planned");
    json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
    assert!(!h.repo_dir.join("flake.lock").exists());

    h.set_next_flake_lock("rev-newer", "sha256-newer=", "other-newer");
    h.clear_state("nix-calls");
    let report = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(report["previewReused"], true);
    assert!(h.read_flake_lock().contains("rev-planned"));
}

#[test]
fn build_and_update_reject_a_target_that_the_output_lacks() {
    let h = TestHarness::new("output-unknown-target");
    for args in [
        &["update", "--target", "bogus"][..],
        &["build", "--target", "bogus"],
    ] {
        let stderr = failure(h.run_nfu(args), 1);
        assert!(stderr.contains("bogus"), "{args:?}: {stderr}");
    }
    json_failure(h.run_nfu(&["status", "--target", "bogus", "--json"]), 1);
}
