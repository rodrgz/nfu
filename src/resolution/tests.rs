use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet, VecDeque};

use crate::history::{
    ApprovedBuildRecord, BuildIdentity, HistoryError, HistoryLedgerPort, HistoryReadPort,
    PreparedHistoryAppend, Validation,
};
use crate::lockfile::{
    FlakeLock, LockedSource, NfuLock, OverrideEntry, OverrideReason, OverrideSource,
};
use crate::policy::{EffectivePolicy, FallbackOrder, PackageMode, RepoConfig, TargetConfig};
use crate::shared::failure::FailureKind;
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
    /// How the checks of the package set and of the whole target fail.
    package_set_failure: Option<NixFailureKind>,
    target_failure: Option<NixFailureKind>,
    raw_failure: Option<NixFailureKind>,
    revisions: RefCell<VecDeque<String>>,
    eval_rev_calls: Cell<usize>,
    allow_local_build: bool,
    remote: RefCell<VecDeque<bool>>,
    remote_calls: Cell<usize>,
    remote_results: RefCell<VecDeque<Result<Option<String>, NixFailure>>>,
    raw_responses: RefCell<BTreeMap<String, VecDeque<Result<String, NixFailure>>>>,
    affected_drvs: Option<HashSet<String>>,
    recorded_dry_runs: RefCell<Vec<Vec<String>>>,
    realize_results: RefCell<VecDeque<Result<(), NixFailure>>>,
    realize_calls: RefCell<Vec<(Vec<String>, bool)>>,
    /// What automatic discovery finds.
    discovered: Option<DiscoveredPackages>,
    /// Answers explicit discovery with the packages asked for.
    echo_include: bool,
    seen_include: RefCell<Vec<String>>,
    /// A package that does not evaluate while `override_active` is false.
    broken_attr: Option<String>,
    override_active: Cell<bool>,
}

impl TestNix {
    fn is_broken(&self, attr: &str) -> bool {
        !self.override_active.get() && self.broken_attr.as_deref() == Some(attr)
    }
}

impl FlakeInspectorPort for TestNix {
    fn flake_nfu_output(&self, _: &Path) -> Result<Option<Value>, NixFailure> {
        unreachable!("resolution never reads flake.nix")
    }

    fn flake_show_json(&self, _: &Path) -> Result<Value, NixFailure> {
        Ok(Value::Null)
    }

    fn flake_attr_names(&self, _: &Path, _: &str) -> Result<Vec<String>, NixFailure> {
        Ok(Vec::new())
    }

    fn flake_uses_submodules(&self, _: &Path) -> Result<bool, NixFailure> {
        unreachable!("resolution never reads flake.nix")
    }

    fn flake_update(&self, _: &Path, _: &[String]) -> Result<(), NixFailure> {
        Ok(())
    }

    fn settings_fingerprint(&self, _: &Path) -> Result<String, NixFailure> {
        unreachable!()
    }

    fn check_locked_inputs(&self, _: &Path) -> Result<(), NixFailure> {
        unreachable!()
    }
}

fn eval_package_by_eval(
    nix: &dyn BuildProbePort,
    cwd: &Path,
    target: &TargetConfig,
    attr: &str,
) -> Result<(), NixFailure> {
    let installable = target.pkg_installable(attr).unwrap();
    nix.eval_raw(cwd, &format!("{installable}.drvPath"))
        .map(drop)
}

/// Answers an inspection from a fake's scripted evaluations, one attribute at
/// a time.
fn inspect_by_eval(
    nix: &dyn BuildProbePort,
    target: &TargetConfig,
    packages: &[PackageQuery],
) -> Result<Vec<Inspection>, NixFailure> {
    let cwd = Path::new("/unused");
    let eval = |attr: &str, leaf: &str| {
        nix.eval_raw(
            cwd,
            &format!("{}.{leaf}", target.pkg_installable(attr).unwrap()),
        )
    };
    packages
        .iter()
        .map(|package| {
            for attr in [&package.attr, &package.check_attr] {
                match eval(attr, "drvPath") {
                    Ok(_) => {}
                    Err(error) if error.aborts_resolution() => return Err(error),
                    Err(_) => return Ok(Inspection::Failed { attr: attr.clone() }),
                }
            }
            let text = |leaf: &str| match eval(&package.attr, leaf) {
                Err(error) if error.aborts_resolution() => Err(error),
                result => Ok(result.unwrap_or_default()),
            };
            Ok(Inspection::Evaluated(Evaluated {
                version: text("version")?,
                nfu_input: text("passthru.nfuInput")?,
                nfu_revision: text("passthru.nfuRevision")?,
                nfu_nar_hash: text("passthru.nfuNarHash")?,
            }))
        })
        .collect()
}

impl PackageDiscoveryPort for TestNix {
    fn discovery_fingerprint(&self) -> String {
        "test-discovery".into()
    }

    fn check_package_set(&self, _: &Path, _: &TargetConfig) -> Result<(), NixFailure> {
        self.package_set_failure
            .map_or(Ok(()), |kind| Err(failure(kind)))
    }

    fn check_target(&self, _: &Path, _: &TargetConfig) -> Result<(), NixFailure> {
        self.target_failure
            .map_or(Ok(()), |kind| Err(failure(kind)))
    }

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
    ) -> Result<DiscoveredPackages, NixFailure> {
        match self.discovery_failure {
            Some(kind) => Err(failure(kind)),
            None => Ok(self.discovered.clone().expect("unexpected discovery")),
        }
    }

    fn resolve_explicit_packages(
        &self,
        _: &Path,
        _: &TargetConfig,
        config: &PackagesConfig,
        checks: &BTreeMap<String, String>,
        _: &[String],
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        self.seen_include.borrow_mut().clone_from(&config.include);
        match self.discovery_failure {
            Some(kind) => Err(failure(kind)),
            None if self.echo_include => Ok(config
                .include
                .iter()
                .map(|attr| ManagedPackage {
                    check_attr: checks.get(attr).unwrap_or(attr).clone(),
                    eval_ok: !self.is_broken(attr),
                    ..named_package(attr, false)
                })
                .collect()),
            None => Ok(self
                .packages
                .clone()
                .unwrap_or_else(|| vec![package(self.allow_local_build)])),
        }
    }
}

impl BuildProbePort for TestNix {
    fn eval_package(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        attr: &str,
    ) -> Result<(), NixFailure> {
        eval_package_by_eval(self, cwd, target, attr)
    }

    fn inspect_packages(
        &self,
        _: &Path,
        target: &TargetConfig,
        packages: &[PackageQuery],
    ) -> Result<Vec<Inspection>, NixFailure> {
        inspect_by_eval(self, target, packages)
    }

    fn eval_raw(&self, _: &Path, attr: &str) -> Result<String, NixFailure> {
        if let Some(package) = attr.strip_suffix(".drvPath")
            && self.is_broken(package.rsplit('.').next().unwrap_or_default())
        {
            return Err(failure(NixFailureKind::EvalOrBuildFailure));
        }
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
        if attr.ends_with(".passthru.nfuInput") {
            return Ok("nixpkgs-stable".into());
        }
        if attr.ends_with(".passthru.nfuNarHash") {
            return Ok("sha256-tarball=".into());
        }
        match self.raw_failure {
            Some(kind) => Err(failure(kind)),
            None => Ok(DRV.to_string()),
        }
    }

    fn dry_run_installables(
        &self,
        _: &Path,
        installables: &[String],
    ) -> Result<DryRunPlan, NixFailure> {
        self.dry_run_calls.set(self.dry_run_calls.get() + 1);
        self.recorded_dry_runs
            .borrow_mut()
            .push(installables.to_vec());
        self.dry_runs
            .borrow_mut()
            .pop_front()
            .expect("unexpected dry run")
    }

    fn missing_remote_path(
        &self,
        _: &Path,
        _: &str,
        _: &CacheUrl,
    ) -> Result<Option<String>, NixFailure> {
        self.remote_calls.set(self.remote_calls.get() + 1);
        if let Some(res) = self.remote_results.borrow_mut().pop_front() {
            return res;
        }
        let present = self
            .remote
            .borrow_mut()
            .pop_front()
            .expect("unexpected remote cache query");
        Ok((!present).then(|| "missing".to_string()))
    }

    fn build_target(
        &self,
        _: &Path,
        _: &str,
        _: &Path,
        _: Option<&[String]>,
        _: bool,
    ) -> Result<Vec<BuildOutput>, NixFailure> {
        panic!("unexpected target build")
    }

    fn realize_packages(
        &self,
        _: &Path,
        installables: &[String],
        _: &Path,
        binary_only: bool,
        _: bool,
    ) -> Result<(), NixFailure> {
        self.realize_calls
            .borrow_mut()
            .push((installables.to_vec(), binary_only));
        if let Some(res) = self.realize_results.borrow_mut().pop_front() {
            return res;
        }
        panic!("unexpected package realization")
    }

    fn publish_output_links(
        &self,
        _: &Path,
        _: &Path,
        _: &[BuildOutput],
    ) -> Result<Vec<String>, NixFailure> {
        unreachable!()
    }

    fn flake_check(&self, _: &Path, _: bool) -> Result<(), NixFailure> {
        unreachable!()
    }

    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String> {
        drvs.iter()
            .filter(|drv| !drv.contains("trivial"))
            .cloned()
            .collect()
    }

    fn affected_package_drvs(&self, package_drvs: &[String], _: &[String]) -> HashSet<String> {
        match &self.affected_drvs {
            Some(set) => set.clone(),
            None => package_drvs.iter().cloned().collect(),
        }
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
    lookups: RefCell<Vec<[String; 3]>>,
    pub records: Vec<ApprovedBuildRecord>,
    pub fail_append: bool,
}

impl TestHistory {
    /// Every lookup was for a package of the target and primary of `config`.
    fn assert_lookups(&self, packages: &[&str]) {
        let expected: Vec<_> = packages
            .iter()
            .map(|package| ["host", "nixpkgs", package].map(str::to_owned))
            .collect();
        assert_eq!(*self.lookups.borrow(), expected);
    }
}

impl HistoryReadPort for TestHistory {
    fn last_working_primary(
        &self,
        target: &str,
        primary: &str,
        package: &str,
    ) -> Result<Option<LockedSource>, HistoryError> {
        self.lookups
            .borrow_mut()
            .push([target, primary, package].map(str::to_owned));
        Ok(Some(
            LockedSource::from_json(&serde_json::json!({
                "type": "github", "owner": "NixOS", "repo": "nixpkgs",
                "rev": "known-good", "narHash": "sha256-good="
            }))
            .unwrap(),
        ))
    }

    fn latest_for_target(&self, _: &str) -> Result<Option<ApprovedBuildRecord>, HistoryError> {
        Ok(None)
    }

    fn targets(&self) -> Result<std::collections::BTreeSet<String>, HistoryError> {
        unreachable!("resolution never lists targets")
    }

    fn fingerprint(&self) -> Result<Option<String>, HistoryError> {
        Ok(None)
    }

    fn validation(&self, _: &str, _: &str, _: &BuildIdentity) -> Result<Validation, HistoryError> {
        Ok(Validation::Unknown)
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
    ) -> Result<(), HistoryError> {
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

#[derive(Default)]
struct RecordingObserver {
    verbose: RefCell<Vec<String>>,
}

impl RunObserverPort for RecordingObserver {
    fn emit(&self, event: RunEvent<'_>) {
        if let RunEvent::Verbose(line) = event {
            self.verbose.borrow_mut().push(line.to_owned());
        }
    }
}

/// The one target of an `nfu` output with this entry.
fn target_of(entry: Value) -> TargetConfig {
    RepoConfig::from_output(serde_json::json!({"targets": {"host": entry}}))
        .unwrap()
        .targets
        .remove("host")
        .unwrap()
}

/// A NixOS target with flake checks, whose entry holds its policy.
pub(crate) fn config() -> TargetConfig {
    target_of(serde_json::json!({
        "attr": "nixosConfigurations.host",
        "checks": true,
        "inputs": {"primary": "nixpkgs", "secondary": "nixpkgs-stable"},
        "fallback": {"enable": true},
        "packages": {"mode": "explicit", "include": ["firefox"]}
    }))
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
    writes: &mut Vec<NfuLock>,
) -> Result<CandidateEvalResult, EvalDiag> {
    evaluate_with_config(nix, history, config(), writes)
}

fn evaluate_with_config(
    nix: &TestNix,
    history: &TestHistory,
    config: TargetConfig,
    writes: &mut Vec<NfuLock>,
) -> Result<CandidateEvalResult, EvalDiag> {
    evaluate_with_releases(nix, &TestReleaseArchive::default(), history, config, writes)
}

fn evaluate_with_releases(
    nix: &TestNix,
    releases: &TestReleaseArchive,
    history: &TestHistory,
    config: TargetConfig,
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
        target: &config,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|lock| {
            writes.borrow_mut().push(lock.clone());
            Ok(())
        },
        discover_baseline: &|| unreachable!(),
    })
}

#[test]
fn a_failure_while_looking_for_the_cause_leaves_it_open() {
    let mut target = config();
    target.entry.packages.mode = PackageMode::Auto;
    let policy = target.entry_policy();
    let path = Path::new("/worktree");
    let unnamed = || DiscoveredPackages {
        packages: Vec::new(),
        unresolved: serde_json::from_value(serde_json::json!([{"stage": "drvPath"}])).unwrap(),
    };
    for (check, kind) in [
        (None, NixFailureKind::EvalOrBuildFailure),
        (
            Some(NixFailureKind::EvalOrBuildFailure),
            NixFailureKind::EvalOrBuildFailure,
        ),
        (
            Some(NixFailureKind::NetworkInconclusive),
            NixFailureKind::NetworkInconclusive,
        ),
        (
            Some(NixFailureKind::Infrastructure),
            NixFailureKind::Infrastructure,
        ),
        (
            Some(NixFailureKind::Interrupted),
            NixFailureKind::Interrupted,
        ),
    ] {
        let nix = TestNix {
            discovery_failure: Some(NixFailureKind::EvalOrBuildFailure),
            package_set_failure: check,
            target_failure: check,
            ..Default::default()
        };
        let discovery = discover_packages(&nix, path, &target, &policy).unwrap_err();
        let recovery = probe::recover_discovery(
            &nix,
            path,
            &target,
            &policy.packages,
            &mut unnamed(),
            BTreeMap::new(),
        )
        .unwrap_err();
        for error in [&discovery, &recovery] {
            assert_eq!(error.kind, kind, "{}", error.summary);
            let undecided = error.aborts_resolution();
            assert_eq!(
                error.summary.contains("while looking for the cause of"),
                undecided,
                "{}",
                error.summary
            );
            assert!(
                !(undecided && error.summary.contains("packages.mode")),
                "{}",
                error.summary
            );
        }
        assert!(
            recovery.summary.contains("package identity is unknown"),
            "{}",
            recovery.summary
        );
    }
}

#[test]
fn the_combined_check_advises_a_local_build_only_where_one_could_help() {
    for (reason, allow_local_build, advised) in [
        (None, false, true),
        (Some(OverrideReason::CacheMiss), false, true),
        (Some(OverrideReason::CacheMiss), true, false),
        (Some(OverrideReason::EvalFailure), false, false),
    ] {
        let target = config();
        // `q` is checked first and is fine.
        let overrides = [("p", reason), ("q", Some(OverrideReason::CacheMiss))]
            .into_iter()
            .filter_map(|(attr, reason)| {
                let entry = OverrideEntry {
                    source: OverrideSource::Input {
                        input: "nixpkgs-stable".to_owned(),
                    },
                    reason: reason?,
                    detail: String::new(),
                };
                Some((attr.to_owned(), entry))
            })
            .collect();
        let eval = CandidateEvalResult {
            policy: target.entry_policy(),
            packages: vec![
                named_package("q", false),
                named_package("p", allow_local_build),
            ],
            verified_primary_packages: Default::default(),
            selected_overrides: overrides,
            planned_local_builds: Vec::new(),
            notes: Vec::new(),
        };
        let nix = TestNix {
            dry_runs: RefCell::new(VecDeque::from([
                cache_miss(),
                Ok(DryRunPlan::default()),
                cache_miss(),
            ])),
            ..Default::default()
        };
        let headline = verify_combined_binaries(&nix, Path::new("/worktree"), &target, &eval)
            .unwrap_err()
            .headline;
        assert!(headline.starts_with("package 'p' would need"), "{headline}");
        assert_eq!(
            headline.contains("set allowLocalBuild for 'p', or stop managing 'p'"),
            advised,
            "{headline}"
        );
        assert!(headline.contains("stop managing 'p'"), "{headline}");
    }
}

#[test]
fn combined_check_runs_only_with_overrides_and_lists_them_when_the_cause_is_unknown() {
    let target = config();
    let mut eval = CandidateEvalResult {
        policy: target.entry_policy(),
        packages: ["p", "q", "r"]
            .map(|attr| named_package(attr, false))
            .to_vec(),
        verified_primary_packages: Default::default(),
        selected_overrides: BTreeMap::new(),
        planned_local_builds: Vec::new(),
        notes: Vec::new(),
    };
    // TestNix panics on a dry run that it has no answer for.
    let nix = TestNix::default();
    verify_combined_binaries(&nix, Path::new("/worktree"), &target, &eval).unwrap();

    for attr in ["q", "r"] {
        eval.selected_overrides.insert(
            attr.to_owned(),
            OverrideEntry {
                source: OverrideSource::Input {
                    input: "nixpkgs-stable".to_owned(),
                },
                reason: OverrideReason::CacheMiss,
                detail: String::new(),
            },
        );
    }
    // The port answers "affected" for every override when it cannot tell, and
    // for none when the package depends on neither.
    for affected_drvs in [None, Some(HashSet::new())] {
        let nix = TestNix {
            dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss()])),
            affected_drvs,
            ..Default::default()
        };
        let diag =
            verify_combined_binaries(&nix, Path::new("/worktree"), &target, &eval).unwrap_err();
        assert_eq!(diag.kind, FailureKind::NoAcceptableSource);
        assert!(
            diag.headline.starts_with(
                "package 'p' would need a local build with at least one of the overrides of 'q' (nixpkgs-stable), 'r' (nixpkgs-stable) applied"
            ),
            "{}",
            diag.headline
        );
        assert!(
            diag.headline
                .ends_with("or stop managing 'p' or the overridden package"),
            "{}",
            diag.headline
        );
    }
}

#[test]
fn primary_passes_without_overrides() {
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([Ok(DryRunPlan::default())])),
        ..Default::default()
    };
    let history = TestHistory::default();
    assert!(
        evaluate(&nix, &history, &mut Vec::new())
            .unwrap()
            .selected_overrides
            .is_empty()
    );
    history.assert_lookups(&[]);
}

#[test]
fn missing_primary_input_fails_before_discovery_or_probes() {
    let mut cfg = config();
    cfg.entry.inputs.primary = "missing-primary".to_string();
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
    use crate::policy::FallbackStep::*;

    for prefer_secondary_over_last_known_good in [false, true] {
        for first_fails in [false, true] {
            let mut cfg = config();
            if prefer_secondary_over_last_known_good {
                cfg.entry.fallback.order = Some(FallbackOrder::of(vec![Secondary, LastKnownGood]));
            } else {
                cfg.entry.fallback.order = None;
            }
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
                    writes[2].effective_overrides("host")["firefox"].source,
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
            let looked_up = !prefer_secondary_over_last_known_good || first_fails;
            history.assert_lookups(if looked_up { &["firefox"] } else { &[] });
            assert!(nix.dry_runs.borrow().is_empty());
        }
    }
}

#[test]
fn disabled_fallback_is_skipped() {
    use crate::policy::FallbackStep::*;

    for allow_secondary in [false, true] {
        let mut cfg = config();
        cfg.entry.fallback.order = Some(FallbackOrder::of(if allow_secondary {
            vec![Secondary]
        } else {
            vec![LastKnownGood]
        }));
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
        history.assert_lookups(if allow_secondary { &[] } else { &["firefox"] });
    }
}

#[test]
fn network_inconclusive_aborts_without_fallback() {
    aborts_without_fallback(NixFailureKind::NetworkInconclusive, FailureKind::Network);
}

#[test]
fn interrupted_aborts_without_triggering_fallback() {
    aborts_without_fallback(NixFailureKind::Interrupted, FailureKind::Interrupted);
}

fn aborts_without_fallback(failure_kind: NixFailureKind, expected_kind: FailureKind) {
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), Err(failure(failure_kind))])),
        ..Default::default()
    };
    let mut writes = Vec::new();
    let history = TestHistory::default();
    let result = evaluate(&nix, &history, &mut writes);
    assert!(matches!(result, Err(ref diag) if diag.kind == expected_kind));
    assert!(
        writes
            .iter()
            .all(|lock| lock.effective_overrides("host").is_empty())
    );
    history.assert_lookups(&[]);
}

#[test]
fn allow_local_build_dry_run_records_planned_local_build() {
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss()])),
        allow_local_build: true,
        ..Default::default()
    };
    let result = evaluate(&nix, &TestHistory::default(), &mut Vec::new()).unwrap();
    assert_eq!(result.planned_local_builds, ["firefox"]);
    assert!(result.selected_overrides.is_empty());
}

#[test]
fn allow_local_build_applies_only_to_primary_not_fallbacks() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    // 1. Primary eval ok + allow_local_build = true -> plans local build on Primary (no override).
    let nix = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss()])),
        allow_local_build: true,
        ..Default::default()
    };
    let result = evaluate(&nix, &TestHistory::default(), &mut Vec::new()).unwrap();
    assert_eq!(result.planned_local_builds, ["firefox"]);
    assert!(result.selected_overrides.is_empty());

    // 2. Primary eval_ok = false + allow_local_build = true across Cache, LKG, and Secondary ->
    //    NONE of the fallback steps may allow a local build on cache miss; resolution fails.
    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
        LastKnownGood,
        Secondary,
    ]));
    let releases = TestReleaseArchive {
        limit: Some(1),
        entries: vec![Ok(locked_rev("release-1"))],
        ..Default::default()
    };
    let nix = TestNix {
        packages: Some(vec![ManagedPackage {
            eval_ok: false,
            ..package(true)
        }]),
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss(), cache_miss()])),
        revisions: RefCell::new(VecDeque::from(["release-1".into(), "known-good".into()])),
        ..Default::default()
    };
    let err = evaluate_with_releases(
        &nix,
        &releases,
        &TestHistory::default(),
        cfg,
        &mut Vec::new(),
    )
    .err()
    .expect("fallbacks must require binary cache even when allow_local_build = true");
    assert_eq!(err.kind, FailureKind::NoAcceptableSource);
    assert!(
        err.headline.contains("requires local build"),
        "{}",
        err.headline
    );
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn primary_evaluation_failure_redacts_cache_urls() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let raw_url = "https://alice:secret@cache.example.org/nix?token=topsecret";
    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![Cache(
        CacheUrl::parse(raw_url).unwrap(),
    )]));
    let releases = TestReleaseArchive {
        limit: Some(1),
        entries: vec![Ok(locked_rev("release-1"))],
        ..Default::default()
    };
    let said = format!("error: unable to use {raw_url}");
    let nix = TestNix {
        packages: Some(vec![ManagedPackage {
            eval_ok: false,
            ..package(false)
        }]),
        dry_runs: RefCell::new(VecDeque::from([cache_miss()])),
        revisions: RefCell::new(VecDeque::from(["release-1".into()])),
        raw_responses: RefCell::new(BTreeMap::from([(
            ".#nixosConfigurations.host.pkgs.firefox.drvPath".to_owned(),
            VecDeque::from([Err(NixFailure {
                summary: said.clone(),
                stderr: said,
                ..failure(NixFailureKind::EvalOrBuildFailure)
            })]),
        )])),
        ..Default::default()
    };
    let mut writes = Vec::new();
    let err = evaluate_with_releases(&nix, &releases, &TestHistory::default(), cfg, &mut writes)
        .err()
        .expect("no step provides the package");

    for text in [&err.headline, &err.log] {
        assert!(text.contains("https://cache.example.org"), "{text}");
        assert!(!text.contains("secret"), "{text}");
    }
    let locked = format!("{writes:?}");
    assert!(locked.contains("failed evaluation"), "{locked}");
    assert!(!locked.contains("unable to use"), "{locked}");
}

#[test]
fn broken_package_is_isolated_to_last_known_good() {
    let nix = TestNix {
        packages: Some(vec![
            named_package("hello", false),
            ManagedPackage {
                eval_ok: false,
                ..named_package("qutebrowser", false)
            },
        ]),
        dry_runs: RefCell::new(VecDeque::from([
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
        ])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let result = evaluate(&nix, &history, &mut Vec::new()).unwrap();
    assert_eq!(result.selected_overrides.len(), 1);
    assert!(!result.selected_overrides.contains_key("hello"));
    assert!(matches!(
        &result.selected_overrides["qutebrowser"].source,
        OverrideSource::LastKnownGood { .. }
    ));
    assert_eq!(nix.preflight_calls.get(), 1);
    assert_eq!(nix.dry_run_calls.get(), 2);
    history.assert_lookups(&["qutebrowser"]);
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn failed_primary_dry_run_of_an_evaluated_package_aborts_without_fallback() {
    let nix = TestNix {
        packages: Some(vec![
            named_package("hello", false),
            named_package("qutebrowser", false),
        ]),
        dry_runs: RefCell::new(VecDeque::from([
            Err(failure(NixFailureKind::EvalOrBuildFailure)),
            Ok(DryRunPlan::default()),
            Err(failure(NixFailureKind::EvalOrBuildFailure)),
        ])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let mut writes = Vec::new();
    let diag = evaluate(&nix, &history, &mut writes)
        .err()
        .expect("a package that evaluates must not fall back");
    assert_eq!(diag.kind, FailureKind::Machine);
    assert!(diag.headline.contains("qutebrowser"), "{}", diag.headline);
    assert!(
        writes
            .iter()
            .all(|lock| lock.effective_overrides("host").is_empty())
    );
    history.assert_lookups(&[]);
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
    let result = evaluate(&nix, &history, &mut Vec::new()).unwrap();
    assert_eq!(nix.dry_run_calls.get(), 1);
    assert_eq!(nix.preflight_calls.get(), 1);
    assert!(result.selected_overrides.is_empty());
    assert!(result.planned_local_builds.is_empty());
    history.assert_lookups(&[]);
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
    let result = evaluate(&nix, &history, &mut writes);
    assert!(matches!(result, Err(ref diag) if diag.kind == FailureKind::Failure));
    assert!(
        writes
            .iter()
            .all(|lock| lock.effective_overrides("host").is_empty())
    );
    history.assert_lookups(&[]);
    assert_eq!(nix.preflight_calls.get(), 2);
    assert_eq!(nix.dry_run_calls.get(), 1);
    assert!(nix.preflight_results.borrow().is_empty());
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn batch_network_and_interrupted_abort_without_fallback() {
    for (failure_kind, expected_kind) in [
        (NixFailureKind::NetworkInconclusive, FailureKind::Network),
        (NixFailureKind::Interrupted, FailureKind::Interrupted),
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
        let result = evaluate(&nix, &history, &mut writes);
        assert!(matches!(result, Err(ref diag) if diag.kind == expected_kind));
        assert!(
            writes
                .iter()
                .all(|lock| lock.effective_overrides("host").is_empty())
        );
        history.assert_lookups(&[]);
        assert_eq!(nix.preflight_calls.get(), 1);
        assert_eq!(nix.dry_run_calls.get(), 1);
        assert!(nix.dry_runs.borrow().is_empty());
    }
}

#[test]
fn ordered_build_stops_at_its_position_and_primary_only_rejects_misses() {
    use crate::policy::FallbackStep::*;
    for (order, passed) in [(vec![], false), (vec![Build, LastKnownGood], true)] {
        let mut cfg = config();
        cfg.entry.fallback.order = Some(FallbackOrder::of(order));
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
        history.assert_lookups(&[]);
    }
}

#[test]
fn disabled_resolution_goes_directly_to_system_validation() {
    let mut cfg = config();
    cfg.entry.fallback.enable = false;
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

    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
        LastKnownGood,
    ]));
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
    history.assert_lookups(&[]);
    assert!(nix.remote.borrow().is_empty());
}

#[test]
fn cache_step_exhaustion_falls_through_to_last_known_good() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
        LastKnownGood,
    ]));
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
    history.assert_lookups(&["firefox"]);
}

#[test]
fn cache_step_inconclusive_network_error_aborts_without_fallback() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
        LastKnownGood,
    ]));
    let releases = TestReleaseArchive {
        entries: vec![Err(EvalDiag::from_error(
            "inconclusive archive query",
            FailureKind::Network,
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
    assert_eq!(err.kind, FailureKind::Network);
    history.assert_lookups(&[]);
}

#[test]
fn cache_step_reuses_evaluated_pin_across_distinct_cache_steps() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        Cache(CacheUrl::parse("https://cache-a.example").unwrap()),
        Cache(CacheUrl::parse("https://cache-b.example").unwrap()),
    ]));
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

    // 1. secondary = "absent", order = ["primary", "secondary"] -> fails without probing secondary.
    let mut cfg = config();
    cfg.entry.inputs.secondary = Some("absent".into());
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![Secondary]));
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
        target: &cfg,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|lock| {
            writes.borrow_mut().push(lock.clone());
            Ok(())
        },
        discover_baseline: &|| unreachable!(),
    })
    .err()
    .expect("missing secondary with no remaining step must fail");
    assert_eq!(err.kind, FailureKind::NoAcceptableSource);
    assert!(err.headline.contains("absent"), "{}", err.headline);
    assert!(
        writes
            .borrow()
            .iter()
            .all(|lock| lock.effective_overrides("host").is_empty())
    );

    // 2. secondary = "absent", order = ["primary", "secondary", "last_known_good"] -> skips to LKG.
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![Secondary, LastKnownGood]));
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
        target: &cfg,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|_| Ok(()),
        discover_baseline: &|| unreachable!(),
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
        target: &cfg,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|_| Ok(()),
        discover_baseline: &|| unreachable!(),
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
    let base_drv_key = ".#nixosConfigurations.host.pkgs.editor.drvPath".to_string();
    let base_ver_key = ".#nixosConfigurations.host.pkgs.editor.version".to_string();

    // 1. check_attr passes dry-run, but base {editor}.drvPath fails evaluation -> secondary rejected.
    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![Secondary]));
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
    assert_eq!(err.kind, FailureKind::NoAcceptableSource);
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
    assert_eq!(err.kind, FailureKind::Failure);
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
            // Once for the probe and once for the combined check.
            (
                base_ver_key,
                VecDeque::from([
                    Err(failure(NixFailureKind::EvalOrBuildFailure)),
                    Err(failure(NixFailureKind::EvalOrBuildFailure)),
                ]),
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
    let target = &target_of(serde_json::json!({
        "attr": "nixosConfigurations.host",
        "fallback": {"order": ["primary"]},
        "packages": {"include": ["attrMissingForReview"]}
    }));

    let nix = TestNix {
        echo_include: true,
        broken_attr: Some("attrMissingForReview".into()),
        ..Default::default()
    };
    let module = |include: &[&str]| {
        let spec = serde_json::json!({
            "version": 1,
            "buildCommand": null,
            "inputs": {"primary": "nixpkgs", "secondary": null},
            "fallback": {"enable": true, "order": null},
            "packages": {"mode": "explicit", "include": include, "exclude": [], "policy": {}}
        });
        EffectivePolicy::from_nix_spec(&spec, "host").unwrap()
    };

    // The module's policy decides what is included, even with an empty list.
    let pkgs = discover_packages(&nix, Path::new("/wt"), target, &module(&[]))
        .unwrap()
        .packages;
    assert!(pkgs.is_empty());

    // Its own list is the one that discovery gets.
    let policy = module(&["attrMissingForReview"]);
    let pkgs = discover_packages(&nix, Path::new("/wt"), target, &policy)
        .unwrap()
        .packages;
    assert_eq!(*nix.seen_include.borrow(), ["attrMissingForReview"]);
    assert_eq!(pkgs.len(), 1);
    assert_eq!(pkgs[0].attr, "attrMissingForReview");
    assert!(!pkgs[0].eval_ok);
}

#[test]
fn batch_drv_isolation_probes_only_affected_package() {
    let hello = named_package("hello", false);
    let git = named_package("git", false);
    let qutebrowser = named_package("qutebrowser", false);
    let affected = HashSet::from([qutebrowser.drv_path.clone()]);
    let nix = TestNix {
        packages: Some(vec![hello, git, qutebrowser]),
        affected_drvs: Some(affected),
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let result = evaluate(&nix, &history, &mut Vec::new()).unwrap();
    assert_eq!(nix.dry_run_calls.get(), 3);
    assert!(result.verified_primary_packages.contains("hello"));
    assert!(result.verified_primary_packages.contains("git"));
    assert_eq!(result.selected_overrides.len(), 1);
    assert!(result.selected_overrides.contains_key("qutebrowser"));
}

#[test]
fn reprobe_cached_overrides_handles_recovery_switch_reuse_and_live_history() {
    use crate::lockfile::OverrideEntry;
    use crate::policy::{CacheUrl, FallbackStep::*};

    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
        LastKnownGood,
    ]));
    let target = cfg.clone();
    let policy = cfg.entry_policy();
    let candidate_flake_lock: FlakeLock = FLAKE_LOCK_WITH_SECONDARY.parse().unwrap();
    let packages = vec![
        named_package("hello", false),
        named_package("qutebrowser", false),
    ];

    // Seed an initial override on qutebrowser at release-2 (2/10).
    let init_releases = TestReleaseArchive {
        entries: vec![Ok(locked_rev("release-1")), Ok(locked_rev("release-2"))],
        ..Default::default()
    };
    let init_nix = TestNix {
        packages: Some(packages.clone()),
        affected_drvs: Some(HashSet::from([packages[1].drv_path.clone()])),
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
    let initial = evaluate_with_releases(
        &init_nix,
        &init_releases,
        &TestHistory::default(),
        cfg.clone(),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(matches!(
        &initial.selected_overrides["qutebrowser"].source,
        OverrideSource::Release { locked } if locked.rev() == Some("release-2")
    ));

    let run_reprobe = |nix: &TestNix,
                       releases: &TestReleaseArchive,
                       history: &TestHistory,
                       cached: &BTreeMap<String, OverrideEntry>| {
        reprobe_cached_overrides_in_worktree(
            &EvaluationContext {
                nix,
                releases,
                history,
                observer: &TestObserver,
                worktree: Path::new("/worktree"),
                target: &target,
                candidate_flake_lock: &candidate_flake_lock,
                worktree_lock: NfuLock::empty(),
                write_lock: &|_| Ok(()),
                discover_baseline: &|| unreachable!(),
            },
            &policy,
            &packages,
            cached,
            &[],
        )
    };

    // 1. Primary & 1/10 still fail; 2/10 is re-probed (remote cache checked) and kept,
    //    restoring worktree_lock to the active override without running combined verify.
    let releases_reuse = TestReleaseArchive {
        entries: vec![Ok(locked_rev("release-1")), Ok(locked_rev("release-2"))],
        ..Default::default()
    };
    let nix_reuse = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from(["release-1".into(), "release-2".into()])),
        remote: RefCell::new(VecDeque::from([false, true])),
        ..Default::default()
    };
    let reused_writes = RefCell::new(Vec::new());
    let reused = reprobe_cached_overrides_in_worktree(
        &EvaluationContext {
            nix: &nix_reuse,
            releases: &releases_reuse,
            history: &TestHistory::default(),
            observer: &TestObserver,
            worktree: Path::new("/worktree"),
            target: &target,
            candidate_flake_lock: &candidate_flake_lock,
            worktree_lock: NfuLock::empty(),
            write_lock: &|lock| {
                reused_writes.borrow_mut().push(lock.clone());
                Ok(())
            },
            discover_baseline: &|| unreachable!(),
        },
        &policy,
        &packages,
        &initial.selected_overrides,
        &[],
    )
    .unwrap();
    assert!(!reused.selections_changed);
    assert_eq!(nix_reuse.eval_rev_calls.get(), 2);
    assert_eq!(nix_reuse.dry_run_calls.get(), 3);
    assert!(reused.eval.verified_primary_packages.contains("hello"));
    assert_eq!(
        reused.eval.selected_overrides["qutebrowser"].source,
        initial.selected_overrides["qutebrowser"].source
    );
    assert!(
        reused_writes
            .borrow()
            .last()
            .unwrap()
            .effective_overrides("host")
            .contains_key("qutebrowser"),
        "worktree nfu.lock must be restored after probing when selections_changed == false"
    );

    // 1b. Active release-2 loses a dependency on the remote cache -> switches to release-3.
    let releases_lost = TestReleaseArchive {
        entries: vec![
            Ok(locked_rev("release-1")),
            Ok(locked_rev("release-2")),
            Ok(locked_rev("release-3")),
        ],
        ..Default::default()
    };
    let nix_lost = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from([
            "release-1".into(),
            "release-2".into(),
            "release-3".into(),
            "release-3".into(),
        ])),
        remote: RefCell::new(VecDeque::from([false, false, true])),
        ..Default::default()
    };
    let switched_away = run_reprobe(
        &nix_lost,
        &releases_lost,
        &TestHistory::default(),
        &initial.selected_overrides,
    )
    .unwrap();
    assert!(switched_away.selections_changed);
    assert!(matches!(
        &switched_away.eval.selected_overrides["qutebrowser"].source,
        OverrideSource::Release { locked } if locked.rev() == Some("release-3")
    ));

    // 1c. Remote cache query fails inconclusively during fast-path revalidation -> returns Err.
    let releases_net = TestReleaseArchive {
        entries: vec![Ok(locked_rev("release-1")), Ok(locked_rev("release-2"))],
        ..Default::default()
    };
    let nix_net = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from(["release-1".into(), "release-2".into()])),
        remote: RefCell::new(VecDeque::from([false])),
        ..Default::default()
    };
    // Empty remote queue triggers panic in TestNix unless we return Err via missing_remote_path;
    // simulate network error on eval_raw of release-2 instead.
    let mut net_responses = BTreeMap::new();
    net_responses.insert(
        ".#nixosConfigurations.host.pkgs.qutebrowser.passthru.nfuRevision".to_string(),
        VecDeque::from([
            Ok("release-1".into()),
            Err(failure(NixFailureKind::NetworkInconclusive)),
        ]),
    );
    let nix_net_err = TestNix {
        dry_runs: nix_net.dry_runs,
        raw_responses: RefCell::new(net_responses),
        remote: RefCell::new(VecDeque::from([false])),
        ..Default::default()
    };
    let net_err = run_reprobe(
        &nix_net_err,
        &releases_net,
        &TestHistory::default(),
        &initial.selected_overrides,
    )
    .err()
    .expect("inconclusive network error must abort fast-path");
    assert_eq!(net_err.kind, FailureKind::Network);

    // 2. 1/10 recovers -> switches to release-1 and runs combined verification.
    let releases_switch = TestReleaseArchive {
        entries: vec![Ok(locked_rev("release-1")), Ok(locked_rev("release-2"))],
        ..Default::default()
    };
    let nix_switch = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), Ok(DryRunPlan::default())])),
        revisions: RefCell::new(VecDeque::from(["release-1".into(), "release-1".into()])),
        remote: RefCell::new(VecDeque::from([true])),
        ..Default::default()
    };
    let switched = run_reprobe(
        &nix_switch,
        &releases_switch,
        &TestHistory::default(),
        &initial.selected_overrides,
    )
    .unwrap();
    assert!(switched.selections_changed);
    assert_eq!(nix_switch.eval_rev_calls.get(), 2);
    assert!(matches!(
        &switched.eval.selected_overrides["qutebrowser"].source,
        OverrideSource::Release { locked } if locked.rev() == Some("release-1")
    ));

    // 3. Primary recovers -> override removed, 0 release/history lookups, and pkg.version refreshed.
    let releases_clear = TestReleaseArchive::default();
    let nix_clear = TestNix {
        dry_runs: RefCell::new(VecDeque::from([Ok(DryRunPlan::default())])),
        raw_responses: RefCell::new(BTreeMap::from([(
            ".#nixosConfigurations.host.pkgs.qutebrowser.version".to_string(),
            VecDeque::from([Ok("3.8.0-primary".into())]),
        )])),
        ..Default::default()
    };
    let cleared = run_reprobe(
        &nix_clear,
        &releases_clear,
        &TestHistory::default(),
        &initial.selected_overrides,
    )
    .unwrap();
    assert!(cleared.selections_changed);
    assert!(cleared.eval.selected_overrides.is_empty());
    assert!(
        cleared
            .eval
            .verified_primary_packages
            .contains("qutebrowser")
    );
    assert_eq!(cleared.eval.packages[1].version, "3.8.0-primary");
    assert_eq!(releases_clear.calls.get(), 0);
    assert_eq!(nix_clear.dry_run_calls.get(), 1);

    // 4. Live history updated when LastKnownGood precedes Cache -> picks up LKG.
    let mut lkg_first_cfg = cfg;
    lkg_first_cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        LastKnownGood,
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap()),
    ]));
    let lkg_policy = lkg_first_cfg.entry_policy();
    let nix_lkg = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), Ok(DryRunPlan::default())])),
        revisions: RefCell::new(VecDeque::from(["known-good".into(), "known-good".into()])),
        ..Default::default()
    };
    let history = TestHistory::default();
    let lkg_res = reprobe_cached_overrides_in_worktree(
        &EvaluationContext {
            nix: &nix_lkg,
            releases: &TestReleaseArchive::default(),
            history: &history,
            observer: &TestObserver,
            worktree: Path::new("/worktree"),
            target: &target,
            candidate_flake_lock: &candidate_flake_lock,
            worktree_lock: NfuLock::empty(),
            write_lock: &|_| Ok(()),
            discover_baseline: &|| unreachable!(),
        },
        &lkg_policy,
        &packages,
        &initial.selected_overrides,
        &[],
    )
    .unwrap();
    assert!(lkg_res.selections_changed);
    history.assert_lookups(&["qutebrowser"]);
    assert!(matches!(
        &lkg_res.eval.selected_overrides["qutebrowser"].source,
        OverrideSource::LastKnownGood { locked, .. } if locked.rev() == Some("known-good")
    ));
}

#[test]
fn missing_or_mismatched_provenance_markers_fail_update_and_build() {
    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        crate::policy::FallbackStep::Secondary,
    ]));
    let target = cfg.clone();
    let policy = cfg.entry_policy();
    let candidate_flake_lock: FlakeLock = FLAKE_LOCK_WITH_SECONDARY.parse().unwrap();

    // 1. Input override with mismatched passthru.nfuInput is rejected in update.
    let nix_bad_input = TestNix {
        dry_runs: RefCell::new(VecDeque::from([cache_miss(), cache_miss()])),
        raw_responses: RefCell::new(BTreeMap::from([(
            ".#nixosConfigurations.host.pkgs.firefox.passthru.nfuInput".to_string(),
            VecDeque::from([Ok("wrong-input".to_string())]),
        )])),
        ..Default::default()
    };
    let err = evaluate_with_config(
        &nix_bad_input,
        &TestHistory::default(),
        cfg,
        &mut Vec::new(),
    )
    .err()
    .expect("mismatched nfuInput must fail");
    assert!(
        err.headline.contains("nfu.lib.mkOverlay"),
        "{}",
        err.headline
    );

    // 2. Tarball LKG override with missing/mismatched passthru.nfuNarHash is rejected in build validation.
    let tarball_locked: LockedSource = serde_json::from_value(serde_json::json!({
        "type": "tarball",
        "url": "https://example.org/nixpkgs.tar.gz",
        "narHash": "sha256-tarball="
    }))
    .unwrap();
    let overrides = BTreeMap::from([(
        "firefox".to_string(),
        OverrideEntry {
            source: OverrideSource::LastKnownGood {
                locked: tarball_locked,
            },
            reason: OverrideReason::CacheMiss,
            detail: String::new(),
        },
    )]);
    let roots = tempfile::tempdir().unwrap();
    let nix_bad_tarball = TestNix {
        raw_responses: RefCell::new(BTreeMap::from([(
            ".#nixosConfigurations.host.pkgs.firefox.passthru.nfuNarHash".to_string(),
            VecDeque::from([Ok("sha256-wrong=".to_string())]),
        )])),
        ..Default::default()
    };
    let err = validate_locked_packages(
        &nix_bad_tarball,
        LockedPackages {
            cwd: Path::new("/worktree"),
            temporary_roots: roots.path(),
            target: &target,
            policy: &policy,
            flake_lock: &candidate_flake_lock,
            overrides: &overrides,
            verbose: false,
        },
    )
    .expect_err("mismatched nfuNarHash must fail build validation");
    assert!(err.summary.contains("nfu.lib.mkOverlay"), "{}", err.summary);
}

#[test]
fn update_probes_both_base_attr_and_check_attr_matching_build() {
    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        crate::policy::FallbackStep::Secondary,
    ]));
    let editor = ManagedPackage {
        attr: "editor".to_string(),
        check_attr: "check".to_string(),
        allow_local_build: false,
        eval_ok: true,
        drv_path: "/nix/store/22222222222222222222222222222222-check.drv".to_string(),
        version: "1".to_string(),
    };
    let nix = TestNix {
        packages: Some(vec![editor]),
        // Batch sees editor needs local build (even though check_attr drv_path is unaffected),
        // then individual primary probe sees cache_miss, then secondary passes.
        affected_drvs: Some(HashSet::new()),
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ])),
        ..Default::default()
    };
    let res = evaluate_with_config(&nix, &TestHistory::default(), cfg, &mut Vec::new()).unwrap();
    assert!(matches!(
        res.selected_overrides["editor"].source,
        OverrideSource::Input { .. }
    ));
    let expected_pair = vec![
        ".#nixosConfigurations.host.pkgs.editor".to_string(),
        ".#nixosConfigurations.host.pkgs.check".to_string(),
    ];
    let recorded = nix.recorded_dry_runs.borrow();
    assert_eq!(recorded.len(), 3);
    assert!(
        recorded.iter().all(|call| call == &expected_pair),
        "{recorded:?}"
    );
}

#[test]
fn realize_locked_binary_fetches_substitutes_before_realizing_trivial_drvs() {
    let cfg = config();
    let target = cfg.clone();
    let policy = cfg.entry_policy();
    let flake_lock: FlakeLock = FLAKE_LOCK.parse().unwrap();
    let roots = tempfile::tempdir().unwrap();

    let plan_with_trivial = || DryRunPlan {
        will_be_built: vec!["/nix/store/aaa-trivial.drv".to_string()],
        will_be_fetched: vec!["/nix/store/bbb-dep".to_string()],
        output_paths: Some(vec!["/nix/store/ccc-pkg".to_string()]),
        raw_stderr: String::new(),
    };

    // 1. Success path: will_be_fetched (binary_only=true) runs strictly before trivial_drvs (binary_only=false).
    let nix_ok = TestNix {
        dry_runs: RefCell::new(VecDeque::from([Ok(plan_with_trivial())])),
        realize_results: RefCell::new(VecDeque::from([Ok(()), Ok(()), Ok(())])),
        affected_drvs: Some(HashSet::new()),
        ..Default::default()
    };
    validate_locked_packages(
        &nix_ok,
        LockedPackages {
            cwd: Path::new("/worktree"),
            temporary_roots: roots.path(),
            target: &target,
            policy: &policy,
            flake_lock: &flake_lock,
            overrides: &BTreeMap::new(),
            verbose: false,
        },
    )
    .unwrap();
    assert_eq!(
        *nix_ok.realize_calls.borrow(),
        vec![
            (vec!["/nix/store/bbb-dep".to_string()], true),
            (vec!["/nix/store/aaa-trivial.drv^*".to_string()], false),
            (vec!["/nix/store/ccc-pkg".to_string()], true),
        ]
    );

    // 2. If substitute fetch fails, trivial_drvs must never be built locally.
    let nix_fail = TestNix {
        dry_runs: RefCell::new(VecDeque::from([Ok(plan_with_trivial())])),
        realize_results: RefCell::new(VecDeque::from([Err(failure(
            NixFailureKind::EvalOrBuildFailure,
        ))])),
        affected_drvs: Some(HashSet::new()),
        ..Default::default()
    };
    let err = validate_locked_packages(
        &nix_fail,
        LockedPackages {
            cwd: Path::new("/worktree"),
            temporary_roots: roots.path(),
            target: &target,
            policy: &policy,
            flake_lock: &flake_lock,
            overrides: &BTreeMap::new(),
            verbose: false,
        },
    )
    .unwrap_err();
    assert!(err.summary.contains("substitute-only"), "{err}");
    assert_eq!(err.kind, NixFailureKind::EvalOrBuildFailure);
    assert_eq!(nix_fail.realize_calls.borrow().len(), 1);
}

#[test]
fn locked_validation_tells_a_missing_binary_from_a_dry_run_that_decided_nothing() {
    let cfg = config();
    let target = cfg.clone();
    let policy = cfg.entry_policy();
    let flake_lock: FlakeLock = FLAKE_LOCK.parse().unwrap();
    let roots = tempfile::tempdir().unwrap();
    for (dry_run, expected) in [
        (cache_miss(), NixFailureKind::MissingBinary),
        (
            Err(failure(NixFailureKind::EvalOrBuildFailure)),
            NixFailureKind::PrimaryDryRun,
        ),
        (
            Err(failure(NixFailureKind::NetworkInconclusive)),
            NixFailureKind::NetworkInconclusive,
        ),
    ] {
        let nix = TestNix {
            dry_runs: RefCell::new(VecDeque::from([dry_run])),
            ..Default::default()
        };
        let err = validate_locked_packages(
            &nix,
            LockedPackages {
                cwd: Path::new("/worktree"),
                temporary_roots: roots.path(),
                target: &target,
                policy: &policy,
                flake_lock: &flake_lock,
                overrides: &BTreeMap::new(),
                verbose: false,
            },
        )
        .unwrap_err();
        assert_eq!(err.kind, expected, "{err}");
    }
}

#[test]
fn incomplete_auto_discovery_consults_baseline_and_respects_exclude() {
    use crate::policy::{FallbackStep::*, PackageMode, TargetType};

    let mut cfg = config();
    cfg.entry.packages.mode = PackageMode::Auto;
    cfg.entry.packages.exclude = vec!["excludedPkg".to_string()];
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![Secondary]));
    let target = TargetConfig {
        name: "home".to_string(),
        target_type: TargetType::HomeManager,
        attr: "homeConfigurations.user".to_string(),
        pkgs_attr: None,
        checks: false,
        entry: cfg.entry,
    };
    let candidate_flake_lock: FlakeLock = FLAKE_LOCK_WITH_SECONDARY.parse().unwrap();

    let healthy = |incomplete: bool| {
        Some(DiscoveredPackages {
            packages: vec![named_package("healthy", false)],
            unresolved: serde_json::from_value(if incomplete {
                serde_json::json!([{"attr":"brokenOnPrimary","checkAttr":"brokenOnPrimary","stage":"drvPath"}])
            } else {
                serde_json::json!([])
            })
            .unwrap(),
        })
    };

    let baseline_pkgs = vec![
        named_package("healthy", false),
        named_package("brokenOnPrimary", false),
        named_package("excludedPkg", false),
    ];

    // 1. incomplete == true: consults discover_baseline, re-introduces brokenOnPrimary with eval_ok=false
    //    (resolving via Secondary), while skipping excludedPkg.
    let nix_incomplete = TestNix {
        discovered: healthy(true),
        echo_include: true,
        broken_attr: Some("brokenOnPrimary".to_string()),
        dry_runs: RefCell::new(VecDeque::from([
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
        ])),
        ..Default::default()
    };
    let baseline_calls = Cell::new(0usize);
    let evaluate_partial = |nix: &TestNix| {
        evaluate_candidate_in_worktree(&EvaluationContext {
            nix,
            releases: &TestReleaseArchive::default(),
            history: &TestHistory::default(),
            observer: &TestObserver,
            worktree: Path::new("/worktree"),
            target: &target,
            candidate_flake_lock: &candidate_flake_lock,
            worktree_lock: NfuLock::empty(),
            write_lock: &|lock| {
                nix.override_active.set(
                    lock.effective_overrides(&target.name)
                        .contains_key("brokenOnPrimary"),
                );
                Ok(())
            },
            discover_baseline: &|| {
                baseline_calls.set(baseline_calls.get() + 1);
                Ok(DiscoveredPackages {
                    packages: baseline_pkgs.clone(),
                    unresolved: Vec::new(),
                })
            },
        })
    };
    let eval_incomplete = evaluate_partial(&nix_incomplete).unwrap();
    assert_eq!(baseline_calls.get(), 1);
    assert!(matches!(
        eval_incomplete
            .selected_overrides
            .get("brokenOnPrimary")
            .map(|entry| &entry.source),
        Some(OverrideSource::Input { input }) if input == "nixpkgs-stable"
    ));
    assert!(
        !eval_incomplete
            .packages
            .iter()
            .any(|p| p.attr == "excludedPkg")
    );
    assert!(
        eval_incomplete
            .verified_primary_packages
            .contains("healthy")
    );

    for (failure_kind, expected_kind) in [
        (NixFailureKind::NetworkInconclusive, FailureKind::Network),
        (NixFailureKind::Interrupted, FailureKind::Interrupted),
    ] {
        let failing = TestNix {
            discovered: healthy(true),
            discovery_failure: Some(failure_kind),
            ..Default::default()
        };
        assert!(matches!(
            evaluate_partial(&failing),
            Err(diag) if diag.kind == expected_kind && diag.log.contains("fixture stderr")
        ));
    }

    // 2. incomplete == false: removed/absent baseline package is NOT re-introduced.
    let nix_complete = TestNix {
        discovered: healthy(false),
        dry_runs: RefCell::new(VecDeque::from([Ok(DryRunPlan::default())])),
        ..Default::default()
    };
    let eval_complete = evaluate_candidate_in_worktree(&EvaluationContext {
        nix: &nix_complete,
        releases: &TestReleaseArchive::default(),
        history: &TestHistory::default(),
        observer: &TestObserver,
        worktree: Path::new("/worktree"),
        target: &target,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|_| Ok(()),
        discover_baseline: &|| panic!("baseline discovery must not run when complete"),
    })
    .unwrap();
    assert!(eval_complete.selected_overrides.is_empty());
    assert_eq!(eval_complete.packages.len(), 1);
    assert_eq!(eval_complete.packages[0].attr, "healthy");
}

#[test]
fn cache_step_explains_skipped_remote_query_and_redacts_urls() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let raw_url = "https://alice:secret@cache.example.org/nix?token=topsecret#frag";
    let candidate_flake_lock: FlakeLock = FLAKE_LOCK.parse().unwrap();

    for (eval_ok, allow_local_build) in [(true, false), (false, true)] {
        let mut cfg = config();
        cfg.entry.fallback.order = Some(FallbackOrder::of(vec![Cache(
            CacheUrl::parse(raw_url).unwrap(),
        )]));
        let target = cfg;
        let releases = TestReleaseArchive {
            limit: Some(1),
            entries: vec![Ok(locked_rev("release-1"))],
            ..Default::default()
        };
        let dry_runs = if eval_ok {
            VecDeque::from([
                cache_miss(),
                cache_miss(),
                Ok(DryRunPlan {
                    will_be_built: vec![DRV.to_string()],
                    raw_stderr: format!(
                        "building from {raw_url}: /nix/store/11111111111111111111111111111111-firefox.drv"
                    ),
                    ..Default::default()
                }),
            ])
        } else {
            VecDeque::from([Ok(DryRunPlan {
                will_be_built: vec![DRV.to_string()],
                raw_stderr: format!(
                    "building from {raw_url}: /nix/store/11111111111111111111111111111111-firefox.drv"
                ),
                ..Default::default()
            })])
        };
        let nix = TestNix {
            packages: Some(vec![ManagedPackage {
                eval_ok,
                ..package(allow_local_build)
            }]),
            dry_runs: RefCell::new(dry_runs),
            revisions: RefCell::new(VecDeque::from(["release-1".into()])),
            ..Default::default()
        };
        let observer = RecordingObserver::default();
        let writes = RefCell::new(Vec::new());
        let err = evaluate_candidate_in_worktree(&EvaluationContext {
            nix: &nix,
            releases: &releases,
            history: &TestHistory::default(),
            observer: &observer,
            worktree: Path::new("/worktree"),
            target: &target,
            candidate_flake_lock: &candidate_flake_lock,
            worktree_lock: NfuLock::empty(),
            write_lock: &|lock| {
                writes.borrow_mut().push(lock.clone());
                Ok(())
            },
            discover_baseline: &|| unreachable!(),
        })
        .err()
        .expect("local build requirement must reject release pin without remote query");

        assert_eq!(err.kind, FailureKind::NoAcceptableSource);

        assert_eq!(nix.remote_calls.get(), 0);
        assert!(
            err.headline.contains("requires local build"),
            "{}",
            err.headline
        );
        assert!(
            err.headline
                .contains("skipped remote cache query (https://cache.example.org)"),
            "{}",
            err.headline
        );
        assert!(
            !err.headline.contains("missing transitive closure"),
            "{}",
            err.headline
        );
        let verbose_joined = observer.verbose.borrow().join("\n");
        assert!(
            verbose_joined.contains("skipped remote cache query (https://cache.example.org)"),
            "{verbose_joined}"
        );
        for text in [&err.headline, &err.log, &verbose_joined] {
            for secret in ["alice", "secret", "topsecret", "frag"] {
                assert!(!text.contains(secret), "leaked {secret} in {text}");
            }
        }
    }
}

#[test]
fn cache_step_handles_complete_missing_and_inconclusive_remote_cache_outcomes() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let raw_url = "https://alice:secret@cache.example.org/nix?token=topsecret#frag";
    let candidate_flake_lock: FlakeLock = FLAKE_LOCK.parse().unwrap();
    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        Cache(CacheUrl::parse(raw_url).unwrap()),
        LastKnownGood,
    ]));
    let target = cfg.clone();

    // 1. Local plan needs no build + complete closure -> selects release-1.
    let releases_ok = TestReleaseArchive {
        limit: Some(1),
        entries: vec![Ok(locked_rev("release-1"))],
        ..Default::default()
    };
    let nix_ok = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from(["release-1".into(), "release-1".into()])),
        remote_results: RefCell::new(VecDeque::from([Ok(None)])),
        ..Default::default()
    };
    let ok = evaluate_with_releases(
        &nix_ok,
        &releases_ok,
        &TestHistory::default(),
        cfg.clone(),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(nix_ok.remote_calls.get(), 1);
    assert!(matches!(
        &ok.selected_overrides["firefox"].source,
        OverrideSource::Release { locked } if locked.rev() == Some("release-1")
    ));

    // 2. Local plan needs no build + missing closure -> reports missing transitive closure and advances.
    let releases_miss = TestReleaseArchive {
        limit: Some(1),
        entries: vec![Ok(locked_rev("release-1"))],
        ..Default::default()
    };
    let nix_miss = TestNix {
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
        remote_results: RefCell::new(VecDeque::from([Ok(Some(format!(
            "/nix/store/deadbeef-dep (from {raw_url})"
        )))])),
        ..Default::default()
    };
    let observer = RecordingObserver::default();
    let history_miss = TestHistory::default();
    let miss_res = evaluate_candidate_in_worktree(&EvaluationContext {
        nix: &nix_miss,
        releases: &releases_miss,
        history: &history_miss,
        observer: &observer,
        worktree: Path::new("/worktree"),
        target: &target,
        candidate_flake_lock: &candidate_flake_lock,
        worktree_lock: NfuLock::empty(),
        write_lock: &|_| Ok(()),
        discover_baseline: &|| unreachable!(),
    })
    .unwrap();
    assert_eq!(nix_miss.remote_calls.get(), 1);
    history_miss.assert_lookups(&["firefox"]);
    assert!(matches!(
        &miss_res.selected_overrides["firefox"].source,
        OverrideSource::LastKnownGood { locked, .. } if locked.rev() == Some("known-good")
    ));
    let verbose_miss = observer.verbose.borrow().join("\n");
    assert!(
        verbose_miss
            .contains("missing transitive closure on remote cache (https://cache.example.org)"),
        "{verbose_miss}"
    );
    for secret in ["alice", "secret", "topsecret", "frag"] {
        assert!(!verbose_miss.contains(secret), "leaked {secret}");
    }

    // 3. Local plan needs no build + inconclusive remote query -> aborts without advancing or promoting.
    let releases_err = TestReleaseArchive {
        limit: Some(1),
        entries: vec![Ok(locked_rev("release-1"))],
        ..Default::default()
    };
    let nix_err = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from(["release-1".into()])),
        remote_results: RefCell::new(VecDeque::from([Err(failure(
            NixFailureKind::NetworkInconclusive,
        ))])),
        ..Default::default()
    };
    let history_err = TestHistory::default();
    let err = evaluate_with_releases(&nix_err, &releases_err, &history_err, cfg, &mut Vec::new())
        .err()
        .expect("inconclusive remote cache query must abort");
    assert_eq!(err.kind, FailureKind::Network);
    assert_eq!(nix_err.remote_calls.get(), 1);
    assert_eq!(nix_err.eval_rev_calls.get(), 1);
    history_err.assert_lookups(&[]);
}

#[test]
fn reprobe_cached_overrides_skips_remote_query_on_local_build_and_checks_remote_outcomes() {
    use crate::policy::{CacheUrl, FallbackStep::*};

    let raw_url = "https://alice:secret@cache.example.org/nix?token=topsecret#frag";
    let mut cfg = config();
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![
        Cache(CacheUrl::parse(raw_url).unwrap()),
        LastKnownGood,
    ]));
    let target = cfg.clone();
    let policy = cfg.entry_policy();
    let candidate_flake_lock: FlakeLock = FLAKE_LOCK.parse().unwrap();
    let packages = vec![package(false)];
    let cached = BTreeMap::from([(
        "firefox".to_string(),
        OverrideEntry {
            source: OverrideSource::Release {
                locked: locked_rev("release-1"),
            },
            reason: OverrideReason::CacheMiss,
            detail: "cached".to_string(),
        },
    )]);

    // 1. Local plan for release-1 requires build -> remote query skipped (0 calls), LKG selected.
    let releases_skip = TestReleaseArchive {
        limit: Some(1),
        entries: vec![Ok(locked_rev("release-1"))],
        ..Default::default()
    };
    let nix_skip = TestNix {
        dry_runs: RefCell::new(VecDeque::from([
            cache_miss(),
            Ok(DryRunPlan {
                will_be_built: vec![DRV.to_string()],
                ..Default::default()
            }),
            Ok(DryRunPlan::default()),
        ])),
        revisions: RefCell::new(VecDeque::from([
            "release-1".into(),
            "known-good".into(),
            "known-good".into(),
        ])),
        ..Default::default()
    };
    let observer = RecordingObserver::default();
    let skip_res = reprobe_cached_overrides_in_worktree(
        &EvaluationContext {
            nix: &nix_skip,
            releases: &releases_skip,
            history: &TestHistory::default(),
            observer: &observer,
            worktree: Path::new("/worktree"),
            target: &target,
            candidate_flake_lock: &candidate_flake_lock,
            worktree_lock: NfuLock::empty(),
            write_lock: &|_| Ok(()),
            discover_baseline: &|| unreachable!(),
        },
        &policy,
        &packages,
        &cached,
        &[],
    )
    .unwrap();
    assert_eq!(nix_skip.remote_calls.get(), 0);
    assert!(skip_res.selections_changed);
    assert!(matches!(
        &skip_res.eval.selected_overrides["firefox"].source,
        OverrideSource::LastKnownGood { locked, .. } if locked.rev() == Some("known-good")
    ));
    let verbose = observer.verbose.borrow().join("\n");
    assert!(
        verbose.contains("skipped remote cache query (https://cache.example.org)"),
        "{verbose}"
    );
    for secret in ["alice", "secret", "topsecret", "frag"] {
        assert!(!verbose.contains(secret), "leaked {secret}");
    }

    // 2. Local plan needs no build: complete / missing / inconclusive remote cache outcomes.
    for outcome in [
        Ok(None),
        Ok(Some("/nix/store/deadbeef-dep".to_string())),
        Err(failure(NixFailureKind::NetworkInconclusive)),
    ] {
        let releases = TestReleaseArchive {
            limit: Some(1),
            entries: vec![Ok(locked_rev("release-1"))],
            ..Default::default()
        };
        let dry_runs = match &outcome {
            Ok(Some(_)) => VecDeque::from([
                cache_miss(),
                Ok(DryRunPlan::default()),
                Ok(DryRunPlan::default()),
            ]),
            _ => VecDeque::from([cache_miss(), Ok(DryRunPlan::default())]),
        };
        let revisions = match &outcome {
            Ok(Some(_)) => {
                VecDeque::from(["release-1".into(), "known-good".into(), "known-good".into()])
            }
            _ => VecDeque::from(["release-1".into()]),
        };
        let nix = TestNix {
            dry_runs: RefCell::new(dry_runs),
            revisions: RefCell::new(revisions),
            remote_results: RefCell::new(VecDeque::from([outcome.clone()])),
            ..Default::default()
        };
        let history = TestHistory::default();
        let res = reprobe_cached_overrides_in_worktree(
            &EvaluationContext {
                nix: &nix,
                releases: &releases,
                history: &history,
                observer: &TestObserver,
                worktree: Path::new("/worktree"),
                target: &target,
                candidate_flake_lock: &candidate_flake_lock,
                worktree_lock: NfuLock::empty(),
                write_lock: &|_| Ok(()),
                discover_baseline: &|| unreachable!(),
            },
            &policy,
            &packages,
            &cached,
            &[],
        );
        assert_eq!(nix.remote_calls.get(), 1);
        match outcome {
            Ok(None) => {
                let res = res.unwrap();
                assert!(!res.selections_changed);
                assert!(matches!(
                    &res.eval.selected_overrides["firefox"].source,
                    OverrideSource::Release { locked } if locked.rev() == Some("release-1")
                ));
            }
            Ok(Some(_)) => {
                let res = res.unwrap();
                assert!(res.selections_changed);
                assert!(matches!(
                    &res.eval.selected_overrides["firefox"].source,
                    OverrideSource::LastKnownGood { locked, .. } if locked.rev() == Some("known-good")
                ));
            }
            Err(_) => {
                let err = res.err().expect("inconclusive query must abort");
                assert_eq!(err.kind, FailureKind::Network);
                history.assert_lookups(&[]);
            }
        }
    }
}

#[test]
fn incomplete_discovery_drops_the_override_of_an_excluded_package() {
    use crate::policy::{FallbackStep::*, PackageMode, TargetType};

    let mut cfg = config();
    cfg.entry.packages.mode = PackageMode::Auto;
    cfg.entry.packages.exclude = vec!["excludedPkg".to_string()];
    cfg.entry.fallback.order = Some(FallbackOrder::of(vec![Secondary]));
    let target = TargetConfig {
        name: "home".to_string(),
        target_type: TargetType::HomeManager,
        attr: "homeConfigurations.user".to_string(),
        pkgs_attr: None,
        checks: false,
        entry: cfg.entry,
    };
    let mut lock = NfuLock::empty();
    lock.set_overrides_for_target(
        "home",
        "nixpkgs",
        BTreeMap::from([(
            "excludedPkg".to_string(),
            OverrideEntry {
                source: OverrideSource::Input {
                    input: "nixpkgs-stable".into(),
                },
                reason: OverrideReason::CacheMiss,
                detail: String::new(),
            },
        )]),
    );
    let nix = TestNix {
        discovered: Some(DiscoveredPackages {
            packages: vec![named_package("healthy", false)],
            unresolved: serde_json::from_value(serde_json::json!([
                {"attr":"brokenOnPrimary","checkAttr":"brokenOnPrimary","stage":"drvPath"}
            ]))
            .unwrap(),
        }),
        echo_include: true,
        dry_runs: RefCell::new(VecDeque::from([Ok(DryRunPlan::default())])),
        ..Default::default()
    };
    let written = RefCell::new(Vec::new());
    let result = evaluate_candidate_in_worktree(&EvaluationContext {
        nix: &nix,
        releases: &TestReleaseArchive::default(),
        history: &TestHistory::default(),
        observer: &TestObserver,
        worktree: Path::new("/worktree"),
        target: &target,
        candidate_flake_lock: &FLAKE_LOCK_WITH_SECONDARY.parse().unwrap(),
        worktree_lock: lock,
        write_lock: &|lock| {
            written.borrow_mut().push(lock.clone());
            Ok(())
        },
        discover_baseline: &|| {
            Ok(DiscoveredPackages {
                packages: vec![named_package("excludedPkg", false)],
                unresolved: Vec::new(),
            })
        },
    })
    .unwrap();
    assert_eq!(*nix.seen_include.borrow(), ["brokenOnPrimary"]);
    assert!(!result.packages.iter().any(|pkg| pkg.attr == "excludedPkg"));
    assert!(!result.selected_overrides.contains_key("excludedPkg"));
    let written = written.borrow();
    let last = written.last().expect("a written lock");
    assert!(!last.effective_overrides("home").contains_key("excludedPkg"));
}
