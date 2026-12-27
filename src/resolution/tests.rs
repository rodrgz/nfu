use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};

use crate::history::{
    ApprovedBuildRecord, HistoryCommitError, HistoryError, HistoryLedgerPort, HistoryReadPort,
    LastKnownGood, PreparedHistoryAppend,
};
use crate::lockfile::{FlakeLock, LockedSource, NfuLock, OverrideSource};
use crate::policy::{EffectivePolicy, FallbackStrategy, LegacyFallbackOptions, RepoConfig};
use crate::shared::observer::{RunEvent, RunObserverPort};

use super::*;

#[derive(Default)]
pub(crate) struct TestNix {
    dry_runs: RefCell<VecDeque<Result<DryRunPlan, NixFailure>>>,
    dry_run_calls: Cell<usize>,
    preflight_results: RefCell<VecDeque<Result<(), NixFailure>>>,
    preflight_calls: Cell<usize>,
    packages: Option<Vec<ManagedPackage>>,
    discovery_failure: Option<NixFailureKind>,
    raw_failure: Option<NixFailureKind>,
    revisions: RefCell<VecDeque<String>>,
    eval_rev_calls: Cell<usize>,
    allow_local_build: bool,
    remote: RefCell<VecDeque<bool>>,
    raw_responses: RefCell<BTreeMap<String, VecDeque<Result<String, NixFailure>>>>,
}

impl FlakeInspectorPort for TestNix {
    fn flake_show_json(&self, _: &Path) -> Result<Value, NixFailure> {
        Ok(Value::Null)
    }

    fn flake_attr_names(&self, _: &Path, _: &str) -> Result<Vec<String>, NixFailure> {
        Ok(Vec::new())
    }

    fn flake_update(&self, _: &Path, _: &[String]) -> Result<(), NixFailure> {
        Ok(())
    }
}

impl PackageDiscoveryPort for TestNix {
    fn preflight_target_eval(&self, _: &Path, _: &TargetConfig) -> Result<(), NixFailure> {
        self.preflight_calls.set(self.preflight_calls.get() + 1);
        self.preflight_results
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(()))
    }

    fn try_eval_module_spec(
        &self,
        _: &Path,
        _: &TargetConfig,
    ) -> Result<Option<Value>, NixFailure> {
        Ok(None)
    }

    fn discover_packages_auto_standalone(
        &self,
        _: &Path,
        _: &TargetConfig,
        _: &str,
        _: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        unreachable!()
    }

    fn resolve_explicit_packages(
        &self,
        _: &Path,
        _: &TargetConfig,
        _: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        match self.discovery_failure {
            Some(kind) => Err(failure(kind)),
            None => Ok(self
                .packages
                .clone()
                .unwrap_or_else(|| vec![package(self.allow_local_build)])),
        }
    }
}

impl BuildProbePort for TestNix {
    fn eval_raw(&self, _: &Path, attr: &str) -> Result<String, NixFailure> {
        if let Some(result) = self
            .raw_responses
            .borrow_mut()
            .get_mut(attr)
            .and_then(VecDeque::pop_front)
        {
            return result;
        }
        if attr.ends_with(".passthru.nfuRevision") {
            self.eval_rev_calls.set(self.eval_rev_calls.get() + 1);
            return Ok(self
                .revisions
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| "known-good".into()));
        }
        match self.raw_failure {
            Some(kind) => Err(failure(kind)),
            None => Ok(DRV.to_string()),
        }
    }

    fn dry_run_installables(&self, _: &Path, _: &[String]) -> Result<DryRunPlan, NixFailure> {
        self.dry_run_calls.set(self.dry_run_calls.get() + 1);
        self.dry_runs
            .borrow_mut()
            .pop_front()
            .expect("unexpected dry run")
    }

    fn configured_substituters(&self, _: &Path) -> Vec<String> {
        vec!["https://cache.nixos.org".to_string()]
    }

    fn missing_remote_path(
        &self,
        _: &Path,
        _: &str,
        _: &[String],
    ) -> Result<Option<String>, NixFailure> {
        let present = self
            .remote
            .borrow_mut()
            .pop_front()
            .expect("unexpected remote cache query");
        Ok((!present).then(|| "missing".to_string()))
    }

    fn build_no_link(
        &self,
        _: &Path,
        _: &str,
        _: Option<&[String]>,
        _: bool,
    ) -> Result<(), NixFailure> {
        panic!("unexpected local build")
    }

    fn flake_check(&self, _: &Path, _: bool) -> Result<(), NixFailure> {
        unreachable!()
    }

    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String> {
        drvs.to_vec()
    }
}

const DRV: &str = "/nix/store/11111111111111111111111111111111-firefox.drv";

fn package(allow_local_build: bool) -> ManagedPackage {
    ManagedPackage {
        attr: "firefox".to_string(),
        check_attr: "firefox".to_string(),
        allow_local_build,
        eval_ok: true,
        drv_path: DRV.to_string(),
        version: "1".to_string(),
    }
}

fn named_package(attr: &str, allow_local_build: bool) -> ManagedPackage {
    ManagedPackage {
        attr: attr.to_string(),
        check_attr: attr.to_string(),
        allow_local_build,
        eval_ok: true,
        drv_path: format!("/nix/store/11111111111111111111111111111111-{attr}.drv"),
        version: "1".to_string(),
    }
}

fn failure(kind: NixFailureKind) -> NixFailure {
    NixFailure {
        kind,
        command: "nix".to_string(),
        exit_code: Some(1),
        stdout: String::new(),
        stderr: "fixture stderr".to_string(),
        summary: "fixture diagnostic".to_string(),
    }
}

fn cache_miss() -> Result<DryRunPlan, NixFailure> {
    Ok(DryRunPlan {
        will_be_built: vec![DRV.to_string()],
        ..Default::default()
    })
}

#[derive(Default)]
pub(crate) struct TestHistory {
    lookups: Cell<usize>,
    pub records: Vec<ApprovedBuildRecord>,
    pub fail_append: bool,
}

impl HistoryReadPort for TestHistory {
    fn last_working_primary(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Option<LastKnownGood>, HistoryError> {
        self.lookups.set(self.lookups.get() + 1);
        Ok(Some(LastKnownGood {
            locked: LockedSource::from_json(&serde_json::json!({
                "type": "github", "owner": "NixOS", "repo": "nixpkgs",
                "rev": "known-good", "narHash": "sha256-good="
            }))
            .unwrap(),
            approved_commit: Some("baseline".to_string()),
        }))
    }

    fn latest_for_target(&self, _: &str) -> Result<Option<ApprovedBuildRecord>, HistoryError> {
        Ok(None)
    }
}

impl HistoryLedgerPort for TestHistory {
    fn prepare_append(&mut self) -> Result<PreparedHistoryAppend, HistoryError> {
        if self.fail_append {
            return Err(HistoryError::Invalid(
                "failed to prepare history".to_string(),
            ));
        }
        Ok(PreparedHistoryAppend::noop())
    }

    fn commit_append(
        &mut self,
        _: PreparedHistoryAppend,
        record: &ApprovedBuildRecord,
    ) -> Result<(), HistoryCommitError> {
        self.records.push(record.clone());
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct TestReleaseArchive {
    limit: Option<usize>,
    entries: Vec<Result<LockedSource, EvalDiag>>,
    calls: Cell<usize>,
}

impl ReleaseArchivePort for TestReleaseArchive {
    fn limit(&self) -> usize {
        self.limit.unwrap_or(10)
    }

    fn describe(&self, _: &FlakeLock, input: &str) -> String {
        format!("test-channel ({input})")
    }

    fn source(
        &self,
        _: &FlakeLock,
        _: &str,
        index: usize,
        _: &Path,
    ) -> Result<Option<LockedSource>, EvalDiag> {
        self.calls.set(self.calls.get() + 1);
        match self.entries.get(index) {
            Some(Ok(locked)) => Ok(Some(locked.clone())),
            Some(Err(err)) => Err(EvalDiag {
                headline: err.headline.clone(),
                log: err.log.clone(),
                kind: err.kind,
            }),
            None => Ok(None),
        }
    }

    fn metrics(&self) -> String {
        format!("{} lookup(s)", self.calls.get())
    }
}

pub(crate) struct TestObserver;

impl RunObserverPort for TestObserver {
    fn emit(&self, _: RunEvent<'_>) {}
}

pub(crate) fn config(remote_cache_check: bool) -> RepoConfig {
    RepoConfig::parse_toml(&format!(
        r#"
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
checks = true

[fallback]
enable = true
prefer_binary_cache = true
allow_secondary = true
allow_last_known_good = true
remote_cache_check = {remote_cache_check}

[packages]
mode = "explicit"
include = ["firefox"]
"#
    ))
    .unwrap()
}

pub(crate) const FLAKE_LOCK: &str = r#"{
    "version": 7,
    "root": "root",
    "nodes": {
        "root": {"inputs": {"nixpkgs": "nixpkgs"}},
        "nixpkgs": {"locked": {
            "type": "github", "owner": "NixOS", "repo": "nixpkgs",
            "rev": "candidate", "narHash": "sha256-candidate="
        }}
    }
}"#;

pub(crate) const FLAKE_LOCK_WITH_SECONDARY: &str = r#"{
    "version": 7,
    "root": "root",
    "nodes": {
        "root": {"inputs": {"nixpkgs": "nixpkgs", "nixpkgs-stable": "nixpkgs-stable"}},
        "nixpkgs": {"locked": {
            "type": "github", "owner": "NixOS", "repo": "nixpkgs",
            "rev": "candidate", "narHash": "sha256-candidate="
        }},
        "nixpkgs-stable": {"locked": {
            "type": "github", "owner": "NixOS", "repo": "nixpkgs",
            "rev": "stable", "narHash": "sha256-stable="
        }}
    }
}"#;

fn evaluate(
    nix: &TestNix,
    history: &TestHistory,
    remote: bool,
    writes: &mut Vec<NfuLock>,
) -> Result<CandidateEvalResult, EvalDiag> {
    evaluate_with_config(nix, history, config(remote), writes)
}

fn evaluate_with_config(
    nix: &TestNix,
    history: &TestHistory,
    config: RepoConfig,
    writes: &mut Vec<NfuLock>,
) -> Result<CandidateEvalResult, EvalDiag> {
    evaluate_with_releases(nix, &TestReleaseArchive::default(), history, config, writes)
}

fn evaluate_with_releases(
    nix: &TestNix,
    releases: &TestReleaseArchive,
    history: &TestHistory,
    config: RepoConfig,
    writes: &mut Vec<NfuLock>,
) -> Result<CandidateEvalResult, EvalDiag> {
    let candidate_flake_lock: FlakeLock = FLAKE_LOCK_WITH_SECONDARY.parse().unwrap();
    let writes = RefCell::new(writes);
    evaluate_candidate_in_worktree(&EvaluationContext {
        nix,
        releases,
        history,
        observer: &TestObserver,
        worktree: Path::new("/worktree"),
        config: &config,
        target: config.select_target(None).unwrap(),
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|lock| {
            writes.borrow_mut().push(lock.clone());
            Ok(())
        },
        discover_baseline: &|_| Ok(vec![package(false)]),
        dry_run_only: true,
        verbose: false,
    })
}

#[test]
fn primary_passes_without_overrides() {
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([Ok(DryRunPlan::default())])),
        ..Default::default()
    };
    let history = TestHistory::default();
    assert!(
        evaluate(&nix, &history, false, &mut Vec::new())
            .unwrap()
            .selected_overrides
            .is_empty()
    );
    assert_eq!(history.lookups.get(), 0);
}

#[test]
fn missing_primary_input_fails_before_discovery_or_probes() {
    let mut cfg = config(false);
    cfg.inputs.primary = "missing-primary".to_string();
    let nix = TestNix::default();
    let history = TestHistory::default();
    let err = evaluate_with_config(&nix, &history, cfg, &mut Vec::new())
        .err()
        .expect("missing primary input must fail early");
    assert!(
        err.headline
            .contains("input 'missing-primary' not found in flake.lock"),
        "{}",
        err.headline
    );
    assert_eq!(nix.dry_run_calls.get(), 0);
}

#[test]
fn fallback_priority_controls_probe_order() {
    for prefer_secondary_over_last_known_good in [false, true] {
        for first_fails in [false, true] {
            let mut cfg = config(false);
            let FallbackStrategy::Legacy(legacy) = &mut cfg.fallback.strategy else {
                panic!("expected legacy fallback strategy");
            };
            assert!(!legacy.prefer_secondary_over_last_known_good);
            legacy.prefer_secondary_over_last_known_good = prefer_secondary_over_last_known_good;
            let nix = TestNix::default();
            nix.dry_runs
                .borrow_mut()
                .extend([cache_miss(), cache_miss()]);
            if first_fails {
                nix.dry_runs.borrow_mut().push_back(cache_miss());
            }
            nix.dry_runs
                .borrow_mut()
                .push_back(Ok(DryRunPlan::default()));
            let history = TestHistory::default();
            let mut writes = Vec::new();
            let result = evaluate_with_config(&nix, &history, cfg, &mut writes).unwrap();
            assert_eq!(
                matches!(
                    writes[2].global_overrides()["firefox"].source,
                    OverrideSource::Input { .. }
                ),
                prefer_secondary_over_last_known_good
            );
            assert_eq!(
                matches!(
                    result.selected_overrides["firefox"].source,
                    OverrideSource::Input { .. }
                ),
                prefer_secondary_over_last_known_good != first_fails
            );
            assert_eq!(
                history.lookups.get(),
                usize::from(!prefer_secondary_over_last_known_good || first_fails)
            );
            assert!(nix.dry_runs.borrow().is_empty());
        }
    }
}

#[test]
fn disabled_fallback_is_skipped() {
    for allow_secondary in [false, true] {
        let mut cfg = config(false);
        cfg.fallback.allow_secondary = allow_secondary;
        cfg.fallback.allow_last_known_good = !allow_secondary;
        cfg.fallback.strategy = FallbackStrategy::Legacy(LegacyFallbackOptions {
            prefer_secondary_over_last_known_good: !allow_secondary,
            ..LegacyFallbackOptions::default()
        });
        let nix = TestNix::default();
        nix.dry_runs
            .borrow_mut()
            .extend([cache_miss(), cache_miss(), Ok(DryRunPlan::default())]);
        let history = TestHistory::default();
        let result = evaluate_with_config(&nix, &history, cfg, &mut Vec::new()).unwrap();
        assert_eq!(
            matches!(
                result.selected_overrides["firefox"].source,
                OverrideSource::Input { .. }
            ),
            allow_secondary
        );
        assert_eq!(history.lookups.get(), usize::from(!allow_secondary));
    }
}

#[test]
fn network_inconclusive_aborts_without_fallback() {
    aborts_without_fallback(
        NixFailureKind::NetworkInconclusive,
        EvalFailureKind::Network,
    );
}

#[test]
fn interrupted_aborts_without_triggering_fallback() {
    aborts_without_fallback(NixFailureKind::Interrupted, EvalFailureKind::Interrupted);
}

fn aborts_without_fallback(failure_kind: NixFailureKind, expected_kind: EvalFailureKind) {
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), Err(failure(failure_kind))])),
        ..Default::default()
    };
    let mut writes = Vec::new();
    let history = TestHistory::default();
    let result = evaluate(&nix, &history, false, &mut writes);
    assert!(matches!(result, Err(ref diag) if diag.kind == expected_kind));
    assert!(writes.iter().all(|lock| lock.global_overrides().is_empty()));
    assert_eq!(history.lookups.get(), 0);
}

#[test]
fn baseline_probe_propagates_network_inconclusive() {
    baseline_probe_failure(
        NixFailureKind::NetworkInconclusive,
        EvalFailureKind::Network,
    );
}

#[test]
fn baseline_probe_propagates_interruption() {
    baseline_probe_failure(NixFailureKind::Interrupted, EvalFailureKind::Interrupted);
}

fn baseline_probe_failure(failure_kind: NixFailureKind, expected_kind: EvalFailureKind) {
    let nix = TestNix {
        discovery_failure: Some(NixFailureKind::EvalOrBuildFailure),
        raw_failure: Some(failure_kind),
        ..Default::default()
    };
    let mut writes = Vec::new();
    let result = evaluate(&nix, &TestHistory::default(), false, &mut writes);
    assert!(
        matches!(result, Err(ref diag) if diag.kind == expected_kind && diag.log.contains("fixture stderr"))
    );
    assert_eq!(writes.len(), 1);
}

#[test]
fn allow_local_build_dry_run_records_planned_local_build() {
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss()])),
        allow_local_build: true,
        ..Default::default()
    };
    let result = evaluate(&nix, &TestHistory::default(), false, &mut Vec::new()).unwrap();
    assert_eq!(result.planned_local_builds, ["firefox"]);
    assert!(result.selected_overrides.is_empty());
}

#[test]
fn remote_cache_check_triggers_fallback_on_missing_closure() {
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([(); 3].map(|_| Ok(DryRunPlan::default())))),
        remote: RefCell::new(VecDeque::from([false, true])),
        ..Default::default()
    };
    let result = evaluate(&nix, &TestHistory::default(), true, &mut Vec::new()).unwrap();
    assert!(matches!(
        &result.selected_overrides["firefox"].source,
        OverrideSource::LastKnownGood { .. }
    ));
    assert!(nix.remote.borrow().is_empty());
}

#[test]
fn planned_local_build_recorded_when_resolved_via_secondary() {
    let nix = TestNix {
        packages: Some(vec![ManagedPackage {
            eval_ok: false,
            ..package(true)
        }]),
        dry_runs: RefCell::new(VecDeque::from([cache_miss()])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let mut cfg = config(false);
    cfg.fallback.strategy = FallbackStrategy::Legacy(LegacyFallbackOptions {
        prefer_secondary_over_last_known_good: true,
        ..LegacyFallbackOptions::default()
    });
    let result = evaluate_with_config(&nix, &history, cfg, &mut Vec::new()).unwrap();
    assert!(matches!(
        &result.selected_overrides["firefox"].source,
        OverrideSource::Input { .. }
    ));
    assert_eq!(result.planned_local_builds, ["firefox"]);
    assert_eq!(history.lookups.get(), 0);
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn failed_history_probe_can_plan_a_secondary_build() {
    let nix = TestNix {
        packages: Some(vec![ManagedPackage {
            eval_ok: false,
            ..package(true)
        }]),
        dry_runs: RefCell::new(VecDeque::from([
            Err(failure(NixFailureKind::EvalOrBuildFailure)),
            cache_miss(),
        ])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let result = evaluate(&nix, &history, false, &mut Vec::new()).unwrap();
    assert!(matches!(
        result.selected_overrides["firefox"].source,
        OverrideSource::Input { .. }
    ));
    assert_eq!(result.planned_local_builds, ["firefox"]);
    assert_eq!(history.lookups.get(), 1);
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn batch_eval_failure_isolates_broken_package_to_last_known_good() {
    let nix = TestNix {
        packages: Some(vec![
            named_package("hello", false),
            named_package("qutebrowser", false),
        ]),
        dry_runs: RefCell::new(VecDeque::from([
            Err(failure(NixFailureKind::EvalOrBuildFailure)),
            Ok(DryRunPlan::default()),
            Err(failure(NixFailureKind::EvalOrBuildFailure)),
            Ok(DryRunPlan::default()),
        ])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let result = evaluate(&nix, &history, false, &mut Vec::new()).unwrap();
    assert_eq!(result.selected_overrides.len(), 1);
    assert!(!result.selected_overrides.contains_key("hello"));
    assert!(matches!(
        &result.selected_overrides["qutebrowser"].source,
        OverrideSource::LastKnownGood { .. }
    ));
    assert_eq!(nix.preflight_calls.get(), 2);
    assert_eq!(nix.dry_run_calls.get(), 4);
    assert_eq!(history.lookups.get(), 1);
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn batch_healthy_path_makes_single_dry_run_call() {
    let nix = TestNix {
        packages: Some(vec![
            named_package("hello", false),
            named_package("qutebrowser", false),
        ]),
        dry_runs: RefCell::new(VecDeque::from([Ok(DryRunPlan::default())])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let result = evaluate(&nix, &history, false, &mut Vec::new()).unwrap();
    assert_eq!(nix.dry_run_calls.get(), 1);
    assert_eq!(nix.preflight_calls.get(), 1);
    assert!(result.selected_overrides.is_empty());
    assert!(result.planned_local_builds.is_empty());
    assert_eq!(history.lookups.get(), 0);
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn batch_eval_failure_aborts_without_fallback_on_global_preflight_error() {
    let nix = TestNix {
        packages: Some(vec![
            named_package("hello", false),
            named_package("qutebrowser", false),
        ]),
        preflight_results: RefCell::new(VecDeque::from([
            Ok(()),
            Err(failure(NixFailureKind::EvalOrBuildFailure)),
        ])),
        dry_runs: RefCell::new(VecDeque::from([Err(failure(
            NixFailureKind::EvalOrBuildFailure,
        ))])),
        ..Default::default()
    };
    let mut writes = Vec::new();
    let history = TestHistory::default();
    let result = evaluate(&nix, &history, false, &mut writes);
    assert!(matches!(result, Err(ref diag) if diag.kind == EvalFailureKind::LocalModule));
    assert!(writes.iter().all(|lock| lock.global_overrides().is_empty()));
    assert_eq!(history.lookups.get(), 0);
    assert_eq!(nix.preflight_calls.get(), 2);
    assert_eq!(nix.dry_run_calls.get(), 1);
    assert!(nix.preflight_results.borrow().is_empty());
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn batch_network_and_interrupted_abort_without_fallback() {
    for (failure_kind, expected_kind) in [
        (
            NixFailureKind::NetworkInconclusive,
            EvalFailureKind::Network,
        ),
        (NixFailureKind::Interrupted, EvalFailureKind::Interrupted),
    ] {
        let nix = TestNix {
            packages: Some(vec![
                named_package("hello", false),
                named_package("qutebrowser", false),
            ]),
            dry_runs: RefCell::new(VecDeque::from([Err(failure(failure_kind))])),
            ..Default::default()
        };
        let mut writes = Vec::new();
        let history = TestHistory::default();
        let result = evaluate(&nix, &history, false, &mut writes);
        assert!(matches!(result, Err(ref diag) if diag.kind == expected_kind));
        assert!(writes.iter().all(|lock| lock.global_overrides().is_empty()));
        assert_eq!(history.lookups.get(), 0);
        assert_eq!(nix.preflight_calls.get(), 1);
        assert_eq!(nix.dry_run_calls.get(), 1);
        assert!(nix.dry_runs.borrow().is_empty());
    }
}

#[test]
fn ordered_build_stops_at_its_position_and_primary_only_rejects_misses() {
    use crate::policy::FallbackStep::*;
    for (order, passed) in [
        (vec![Primary], false),
        (vec![Primary, Build, LastKnownGood], true),
    ] {
        let mut cfg = config(false);
        cfg.fallback.strategy = FallbackStrategy::Ordered(order);
        let nix = TestNix {
            dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss(), cache_miss()])),
            ..Default::default()
        };
        let history = TestHistory::default();
        let report = evaluate_with_config(&nix, &history, cfg, &mut Vec::new());
        assert_eq!(report.is_ok(), passed);
        if let Ok(report) = report {
            assert_eq!(report.planned_local_builds, ["firefox"]);
            assert!(report.selected_overrides.is_empty());
        }
        assert_eq!(history.lookups.get(), 0);
    }
}

#[test]
fn disabled_resolution_goes_directly_to_system_validation() {
    let mut cfg = config(true);
    cfg.fallback.enable = false;
    let nix = TestNix {
        discovery_failure: Some(NixFailureKind::NetworkInconclusive),
        ..Default::default()
    };
    let eval = evaluate_with_config(&nix, &TestHistory::default(), cfg, &mut Vec::new()).unwrap();
    assert!(eval.selected_overrides.is_empty());
    assert_eq!(nix.dry_run_calls.get(), 0);
}

fn locked_rev(rev: &str) -> LockedSource {
    LockedSource::from_json(&serde_json::json!({
        "type": "github",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": rev,
        "narHash": format!("sha256-{rev}=")
    }))
    .unwrap()
}

#[test]
fn cache_step_resolves_from_earlier_release_and_records_release_override() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let mut cfg = config(false);
    cfg.fallback.strategy = FallbackStrategy::Ordered(vec![
        Primary,
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
        LastKnownGood,
    ]);
    let releases = TestReleaseArchive {
        entries: vec![Ok(locked_rev("release-1")), Ok(locked_rev("release-2"))],
        ..Default::default()
    };
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from([
            "release-1".into(),
            "release-2".into(),
            "release-2".into(),
        ])),
        remote: RefCell::new(VecDeque::from([false, true])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let result = evaluate_with_releases(&nix, &releases, &history, cfg, &mut Vec::new()).unwrap();
    assert!(matches!(
        &result.selected_overrides["firefox"].source,
        OverrideSource::Release { locked } if locked.rev() == Some("release-2")
    ));
    assert_eq!(releases.calls.get(), 2);
    assert_eq!(history.lookups.get(), 0);
    assert!(nix.remote.borrow().is_empty());
}

#[test]
fn cache_step_exhaustion_falls_through_to_last_known_good() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let mut cfg = config(false);
    cfg.fallback.strategy = FallbackStrategy::Ordered(vec![
        Primary,
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
        LastKnownGood,
    ]);
    let releases = TestReleaseArchive {
        entries: vec![Ok(locked_rev("release-1"))],
        ..Default::default()
    };
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from([
            "release-1".into(),
            "known-good".into(),
            "known-good".into(),
        ])),
        remote: RefCell::new(VecDeque::from([false])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let result = evaluate_with_releases(&nix, &releases, &history, cfg, &mut Vec::new()).unwrap();
    assert!(matches!(
        &result.selected_overrides["firefox"].source,
        OverrideSource::LastKnownGood { locked, .. } if locked.rev() == Some("known-good")
    ));
    assert_eq!(releases.calls.get(), 2);
    assert_eq!(history.lookups.get(), 1);
}

#[test]
fn cache_step_inconclusive_network_error_aborts_without_fallback() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let mut cfg = config(false);
    cfg.fallback.strategy = FallbackStrategy::Ordered(vec![
        Primary,
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
        LastKnownGood,
    ]);
    let releases = TestReleaseArchive {
        entries: vec![Err(EvalDiag::from_error(
            "inconclusive archive query",
            EvalFailureKind::Network,
        ))],
        ..Default::default()
    };
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss()])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let err = evaluate_with_releases(&nix, &releases, &history, cfg, &mut Vec::new())
        .err()
        .expect("network failure must abort resolution");
    assert_eq!(err.kind, EvalFailureKind::Network);
    assert_eq!(history.lookups.get(), 0);
}

#[test]
fn cache_step_reuses_evaluated_pin_across_distinct_cache_steps() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let mut cfg = config(false);
    cfg.fallback.strategy = FallbackStrategy::Ordered(vec![
        Primary,
        Cache(CacheUrl::parse("https://cache-a.example").unwrap()),
        Cache(CacheUrl::parse("https://cache-b.example").unwrap()),
    ]);
    let releases = TestReleaseArchive {
        limit: Some(1),
        entries: vec![Ok(locked_rev("release-1"))],
        ..Default::default()
    };
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from(["release-1".into(), "release-1".into()])),
        remote: RefCell::new(VecDeque::from([false, true])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let result = evaluate_with_releases(&nix, &releases, &history, cfg, &mut Vec::new()).unwrap();
    assert!(matches!(
        &result.selected_overrides["firefox"].source,
        OverrideSource::Release { locked } if locked.rev() == Some("release-1")
    ));
    // First cache step evaluated passthru.nfuRevision once; second cache step
    // reused the cached eval + dry-run plan and only verified once more after
    // writing the combined lock.
    assert_eq!(nix.eval_rev_calls.get(), 2);
    assert_eq!(nix.dry_run_calls.get(), 3);
}

#[test]
fn missing_secondary_input_skips_step_or_fails_without_promotion() {
    use crate::policy::FallbackStep::*;

    let candidate_flake_lock: FlakeLock = FLAKE_LOCK.parse().unwrap();
    let target = config(false).select_target(None).unwrap().clone();

    // 1. secondary = "absent", order = ["primary", "secondary"] -> fails without probing secondary.
    let mut cfg = config(false);
    cfg.inputs.secondary = Some("absent".into());
    cfg.fallback.strategy = FallbackStrategy::Ordered(vec![Primary, Secondary]);
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss()])),
        ..Default::default()
    };
    let writes = RefCell::new(Vec::new());
    let err = evaluate_candidate_in_worktree(&EvaluationContext {
        nix: &nix,
        releases: &TestReleaseArchive::default(),
        history: &TestHistory::default(),
        observer: &TestObserver,
        worktree: Path::new("/worktree"),
        config: &cfg,
        target: &target,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|lock| {
            writes.borrow_mut().push(lock.clone());
            Ok(())
        },
        discover_baseline: &|_| Ok(vec![package(false)]),
        dry_run_only: true,
        verbose: false,
    })
    .err()
    .expect("missing secondary with no remaining step must fail");
    assert!(err.headline.contains("absent"), "{}", err.headline);
    assert!(
        writes
            .borrow()
            .iter()
            .all(|lock| lock.global_overrides().is_empty())
    );

    // 2. secondary = "absent", order = ["primary", "secondary", "last_known_good"] -> skips to LKG.
    cfg.fallback.strategy = FallbackStrategy::Ordered(vec![Primary, Secondary, LastKnownGood]);
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let res = evaluate_candidate_in_worktree(&EvaluationContext {
        nix: &nix,
        releases: &TestReleaseArchive::default(),
        history: &history,
        observer: &TestObserver,
        worktree: Path::new("/worktree"),
        config: &cfg,
        target: &target,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|_| Ok(()),
        discover_baseline: &|_| Ok(vec![package(false)]),
        dry_run_only: true,
        verbose: false,
    })
    .expect("should fall through to LKG");
    assert!(matches!(
        res.selected_overrides["firefox"].source,
        OverrideSource::LastKnownGood { .. }
    ));

    // 3. secondary = "absent" when primary passes -> succeeds without touching secondary.
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([Ok(DryRunPlan::default())])),
        ..Default::default()
    };
    let res = evaluate_candidate_in_worktree(&EvaluationContext {
        nix: &nix,
        releases: &TestReleaseArchive::default(),
        history: &TestHistory::default(),
        observer: &TestObserver,
        worktree: Path::new("/worktree"),
        config: &cfg,
        target: &target,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|_| Ok(()),
        discover_baseline: &|_| Ok(vec![package(false)]),
        dry_run_only: true,
        verbose: false,
    })
    .expect("primary passing should ignore missing secondary");
    assert!(res.selected_overrides.is_empty());
}

#[test]
fn secondary_probe_and_combined_verification_require_base_drv_path() {
    use crate::policy::FallbackStep::*;

    let editor = ManagedPackage {
        attr: "editor".to_string(),
        check_attr: "check".to_string(),
        allow_local_build: false,
        eval_ok: true,
        drv_path: DRV.to_string(),
        version: "1".to_string(),
    };
    let base_drv_key = ".#nixosConfigurations.lambda.pkgs.editor.drvPath".to_string();
    let base_ver_key = ".#nixosConfigurations.lambda.pkgs.editor.version".to_string();

    // 1. check_attr passes dry-run, but base {editor}.drvPath fails evaluation -> secondary rejected.
    let mut cfg = config(false);
    cfg.fallback.strategy = FallbackStrategy::Ordered(vec![Primary, Secondary]);
    let nix = TestNix {
        packages: Some(vec![editor.clone()]),
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss()])),
        raw_responses: RefCell::new(BTreeMap::from([(
            base_drv_key.clone(),
            VecDeque::from([Err(failure(NixFailureKind::EvalOrBuildFailure))]),
        )])),
        ..Default::default()
    };
    let err = evaluate_with_config(&nix, &TestHistory::default(), cfg.clone(), &mut Vec::new())
        .err()
        .expect("missing editor.drvPath must reject secondary");
    assert!(
        err.headline.contains("failed evaluation"),
        "{}",
        err.headline
    );

    // 2. Probe succeeds, then combined-lock verification fails on {base}.drvPath -> fails promotion.
    let nix = TestNix {
        packages: Some(vec![editor.clone()]),
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ])),
        raw_responses: RefCell::new(BTreeMap::from([(
            base_drv_key.clone(),
            VecDeque::from([
                Ok(DRV.to_string()),
                Err(failure(NixFailureKind::EvalOrBuildFailure)),
            ]),
        )])),
        ..Default::default()
    };
    let err = evaluate_with_config(&nix, &TestHistory::default(), cfg.clone(), &mut Vec::new())
        .err()
        .expect("combined verification must check base.drvPath");
    assert!(
        err.headline.contains("cannot verify 'editor'"),
        "{}",
        err.headline
    );

    // 3. Valid {base}.drvPath with missing {base}.version -> succeeds with version = "".
    let nix = TestNix {
        packages: Some(vec![editor]),
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ])),
        raw_responses: RefCell::new(BTreeMap::from([
            (
                base_drv_key,
                VecDeque::from([Ok(DRV.to_string()), Ok(DRV.to_string())]),
            ),
            (
                base_ver_key,
                VecDeque::from([Err(failure(NixFailureKind::EvalOrBuildFailure))]),
            ),
        ])),
        ..Default::default()
    };
    let res = evaluate_with_config(&nix, &TestHistory::default(), cfg, &mut Vec::new())
        .expect("missing version must remain non-fatal");
    assert!(matches!(
        res.selected_overrides["editor"].source,
        OverrideSource::Input { .. }
    ));
    assert_eq!(res.packages[0].version, "");
}

#[test]
fn discover_packages_routes_through_effective_policy_without_module_discover() {
    let base = RepoConfig::parse_toml(
        r#"
[inputs]
primary = "nixpkgs"
[fallback]
order = ["primary"]
[packages]
mode = "explicit"
include = ["attrMissingForReview"]
[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
"#,
    )
    .unwrap();
    let target = base.select_target(None).unwrap();

    // 1. v1 module spec omitting `packages` inherits TOML `packages.include` and routes via EffectivePolicy.
    struct SpyDiscoveryNix {
        seen_include: RefCell<Vec<String>>,
    }
    impl PackageDiscoveryPort for SpyDiscoveryNix {
        fn preflight_target_eval(&self, _: &Path, _: &TargetConfig) -> Result<(), NixFailure> {
            Ok(())
        }
        fn try_eval_module_spec(
            &self,
            _: &Path,
            _: &TargetConfig,
        ) -> Result<Option<Value>, NixFailure> {
            Ok(Some(serde_json::json!({ "version": 1 })))
        }
        fn discover_packages_auto_standalone(
            &self,
            _: &Path,
            _: &TargetConfig,
            _: &str,
            _: &PackagesConfig,
        ) -> Result<Vec<ManagedPackage>, NixFailure> {
            unreachable!()
        }
        fn resolve_explicit_packages(
            &self,
            _: &Path,
            _: &TargetConfig,
            packages: &PackagesConfig,
        ) -> Result<Vec<ManagedPackage>, NixFailure> {
            *self.seen_include.borrow_mut() = packages.include.clone();
            Ok(packages
                .include
                .iter()
                .map(|attr| ManagedPackage {
                    attr: attr.clone(),
                    check_attr: attr.clone(),
                    allow_local_build: false,
                    eval_ok: false,
                    drv_path: String::new(),
                    version: String::new(),
                })
                .collect())
        }
    }

    let nix = SpyDiscoveryNix {
        seen_include: RefCell::new(Vec::new()),
    };
    let spec = nix
        .try_eval_module_spec(Path::new("/wt"), target)
        .unwrap()
        .unwrap();
    let policy = EffectivePolicy::from_nix_spec(&spec, &base).unwrap();
    let pkgs = discover_packages(&nix, Path::new("/wt"), target, &policy).unwrap();
    assert_eq!(*nix.seen_include.borrow(), ["attrMissingForReview"]);
    assert_eq!(pkgs.len(), 1);
    assert_eq!(pkgs[0].attr, "attrMissingForReview");
    assert!(!pkgs[0].eval_ok);

    // 2. Explicit `packages.include = []` in v1 module spec clears inherited TOML `include`.
    let cleared_policy = EffectivePolicy::from_nix_spec(
        &serde_json::json!({ "version": 1, "packages": { "include": [] } }),
        &base,
    )
    .unwrap();
    let cleared_pkgs = discover_packages(&nix, Path::new("/wt"), target, &cleared_policy).unwrap();
    assert!(cleared_pkgs.is_empty());
}
