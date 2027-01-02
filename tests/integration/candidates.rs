//! What a fallback step does with what Nix says about its package: one test for
//! each way the evaluation of the candidate can end.

use std::fs;

use super::harness::{
    TestHarness, json_failure, json_success, nix_calls, run_failure, set_in_entry, success,
};

fn set_order(h: &TestHarness, order: &[&str]) {
    set_in_entry(h, "fallback/order", serde_json::json!(order));
}

/// The primary `qutebrowser` is not cached, so `update` probes the secondary.
/// A permitted local build follows it, to show that resolution went on.
fn needs_a_fallback(name: &str) -> TestHarness {
    let h = TestHarness::new(name);
    set_order(&h, &["primary", "secondary", "build"]);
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
fn a_git_remote_that_refuses_to_answer_stops_the_run() {
    let h = needs_a_fallback("candidate-credentials");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/nix-output/git-publickey.stderr"
    );
    h.set_state(
        "override-dry-run",
        &format!("cat '{fixture}' >&2; exit 1\n"),
    );
    assert_stops(&h, 3, "ssh-agent");
}

#[test]
fn a_candidate_that_does_not_evaluate_fails_its_step() {
    let h = needs_a_fallback("candidate-broken");
    h.set_state("candidate-stable", "broken");
    assert_tried_the_next_step(&h);

    // When no step is left, the terminal and the log say what Nix said.
    set_order(&h, &["primary", "secondary"]);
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
    set_in_entry(
        &h,
        "packages/include",
        serde_json::json!(["hello", "qutebrowser"]),
    );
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

/// The primary `qutebrowser` does not evaluate.
fn broken_on_primary(name: &str) -> TestHarness {
    let h = needs_a_fallback(name);
    h.set_state("rule-rev-C:primary", "eval-fail");
    h
}

#[test]
fn a_primary_that_does_not_evaluate_says_why() {
    let h = broken_on_primary("primary-broken");
    let out = h.run_nfu(&["update"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    success(out);
    assert!(stderr.contains("has problems"), "{stderr}");
    // The lock keeps nfu's own words.
    let lock = h.read_nfu_lock();
    assert!(
        lock.contains("\"detail\": \"primary (nixpkgs) failed evaluation\""),
        "{lock}"
    );

    let h = broken_on_primary("primary-broken-alone");
    set_order(&h, &["primary"]);
    let error = run_failure(&h, &["update", "--json"], 4);
    assert!(error.contains("has problems"), "{error}");
    let log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
    assert!(log.contains("This package is broken."), "{log}");
}

#[test]
fn a_primary_with_a_type_error_says_why() {
    let h = broken_on_primary("primary-type-error");
    h.set_state(
        "eval-fail-stderr",
        include_str!("../fixtures/nix-inspect/type-error.stderr"),
    );
    let out = h.run_nfu(&["update"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    success(out);
    assert!(stderr.contains("unexpected argument"), "{stderr}");
}

#[test]
fn a_primary_whose_check_does_not_evaluate_says_why() {
    let h = TestHarness::new("primary-check-broken");
    set_in_entry(&h, "packages/include", serde_json::json!(["editor"]));
    set_in_entry(&h, "packages/policy/editor/checkAttr", "check".into());
    set_order(&h, &["primary"]);
    h.set_next_flake_lock("rev-C", "sha256-hash-C=", "other-C");
    h.set_state("rule-rev-C:primary", "eval-fail");
    h.set_state("eval-fail-attr", "check");
    let error = run_failure(&h, &["update", "--json"], 4);
    assert!(error.contains("has problems"), "{error}");
}

#[test]
fn a_network_error_while_asking_why_the_primary_failed_stops_the_run() {
    let h = broken_on_primary("primary-broken-offline");
    h.set_state(
        "eval-fail-stderr",
        "error: unable to download narinfo: Couldn't resolve host name (6)\n",
    );
    assert_stops(&h, 3, "inconclusive network error evaluating 'qutebrowser'");
}

/// Automatic discovery fails on the primary, with `stderr` as what Nix says.
fn auto_discovery_failing(name: &str, stderr: &str) -> TestHarness {
    let h = needs_a_fallback(name);
    set_in_entry(&h, "packages/mode", "auto".into());
    h.set_state("auto-discovery-stderr", stderr);
    h
}

const TYPE_ERROR: &str = include_str!("../fixtures/nix-inspect/type-error.stderr");
const WAY_OUT: &str = "set packages.mode = \"explicit\"";

#[test]
fn automatic_discovery_that_stops_says_how_to_go_on() {
    let h = auto_discovery_failing("auto-type-error", TYPE_ERROR);
    assert_stops(&h, 1, "unexpected argument");
    let stderr = run_failure(&h, &["update"], 1);
    assert!(stderr.contains(WAY_OUT), "{stderr}");
}

#[test]
fn a_network_error_in_automatic_discovery_suggests_no_change() {
    let h = auto_discovery_failing(
        "auto-offline",
        "error: unable to download narinfo: Couldn't resolve host name (6)\n",
    );
    let stderr = run_failure(&h, &["update"], 3);
    assert!(!stderr.contains(WAY_OUT), "{stderr}");
}

#[test]
fn a_broken_package_set_in_automatic_discovery_suggests_no_change() {
    let h = auto_discovery_failing("auto-broken-set", TYPE_ERROR);
    h.set_state("fail-package-set", "1");
    let stderr = run_failure(&h, &["update"], 1);
    assert!(stderr.contains("package discovery failed"), "{stderr}");
    assert!(!stderr.contains(WAY_OUT), "{stderr}");
}
