//! What a fallback step does with what Nix says about its package: one test for
//! each way the evaluation of the candidate can end.

use std::fs;

use super::harness::{
    TestHarness, json_failure, json_success, nix_calls, rewrite_config, run_failure, success,
};

/// The primary `qutebrowser` is not cached, so `update` probes the secondary.
/// A permitted local build follows it, to show that resolution went on.
fn needs_a_fallback(name: &str) -> TestHarness {
    let h = TestHarness::new(name);
    rewrite_config(&h, |cfg| {
        cfg.replace(
            "[fallback]\n",
            "[fallback]\norder = [\"primary\", \"secondary\", \"build\"]\n",
        )
    });
    h.set_next_flake_lock("rev-C", "sha256-hash-C=", "other-C");
    h.set_state("rule-rev-C:primary", "cache-miss");
    h
}

/// Resolution went past the secondary, to the local build.
fn assert_tried_the_next_step(h: &TestHarness) {
    let report = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(
        report["targets"]["host"]["plannedLocalBuilds"],
        serde_json::json!(["qutebrowser"]),
        "{report}"
    );
}

fn assert_stops(h: &TestHarness, code: i32, expected: &str) {
    let before = (h.read_flake_lock(), h.read_nfu_lock());
    let stderr = run_failure(h, &["update", "--json"], code);
    assert!(stderr.contains(expected), "{expected}: {stderr}");
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), before);
}

#[test]
fn a_candidate_that_evaluates_is_selected() {
    let h = needs_a_fallback("candidate-good");
    let report = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(
        report["targets"]["host"]["activeOverrides"]["qutebrowser"]["input"], "nixpkgs-stable",
        "{report}"
    );
}

#[test]
fn a_candidate_that_does_not_evaluate_fails_its_step() {
    let h = needs_a_fallback("candidate-broken");
    h.set_state("candidate-stable", "broken");
    assert_tried_the_next_step(&h);

    // When no step is left, the terminal and the log say what Nix said.
    rewrite_config(&h, |cfg| cfg.replace(", \"build\"]", "]"));
    let stderr = run_failure(&h, &["update"], 4);
    assert!(stderr.contains("has problems"), "{stderr}");
    let log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
    assert!(log.contains("This package is broken."), "{log}");
}

#[test]
fn a_candidate_without_the_marker_stops_the_run() {
    let h = needs_a_fallback("candidate-unmarked");
    h.set_state("ignore-overlay", "1");
    assert_stops(&h, 1, "check that the target applies nfu.lib.mkOverlay");
}

#[test]
fn a_candidate_that_evaluates_but_fails_its_dry_run_stops_the_run() {
    let h = needs_a_fallback("candidate-dry-run");
    h.set_state("candidate-stable", "dry-run-fails");
    assert_stops(&h, 3, "but its dry-run failed");
}

#[test]
fn a_type_error_of_the_candidate_fails_its_step() {
    let h = needs_a_fallback("candidate-type-error");
    h.set_state("candidate-stable", "type-error");
    assert_tried_the_next_step(&h);
}

#[test]
fn a_type_error_in_the_whole_package_set_stops_the_run() {
    let h = needs_a_fallback("candidate-broken-module");
    h.set_state("candidate-stable", "type-error");
    h.set_state("fail-package-set", "1");
    assert_stops(&h, 1, "local module or flake evaluation error");
}

#[test]
fn explicit_discovery_finds_the_package_with_a_type_error() {
    let h = TestHarness::new("discovery-type-error");
    rewrite_config(&h, |cfg| {
        cfg.replace(
            "include = [\"qutebrowser\"]",
            "include = [\"hello\", \"qutebrowser\"]",
        )
    });
    h.set_next_flake_lock("rev-T", "sha256-hash-T=", "other-T");
    h.set_state("type-error-discovery", "qutebrowser");

    let report = json_success(h.run_nfu(&["update", "--json"]));
    let overrides = report["targets"]["host"]["activeOverrides"]
        .as_object()
        .unwrap();
    assert_eq!(overrides.keys().collect::<Vec<_>>(), ["qutebrowser"]);
    assert_eq!(overrides["qutebrowser"]["reason"], "eval-failure");

    // A package set that does not evaluate is not one package's fault.
    h.set_state("fail-package-set", "1");
    h.clear_state("nix-calls");
    let stderr = json_failure(h.run_nfu(&["update", "--locked", "--json"]), 1);
    assert!(stderr.contains("unexpected argument"), "{stderr}");
    let discoveries = nix_calls(&h)
        .iter()
        .filter(|line| line.starts_with("include = "))
        .count();
    assert_eq!(discoveries, 0, "{:?}", nix_calls(&h));
    fs::remove_file(h.state_dir.join("fail-package-set")).unwrap();
    success(h.run_nfu(&["update", "--locked"]));
}
