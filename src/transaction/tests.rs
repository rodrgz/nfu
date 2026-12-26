use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;

use crate::history::{HistoryReadPort, LastKnownGood};
use crate::lockfile::{LockedSource, OverrideSource};
use crate::policy::{ManagedPackage, PackagesConfig};
use crate::resolution::{
    BuildProbePort, DryRunPlan, FlakeInspectorPort, PackageDiscoveryPort, ReleaseArchivePort,
};
use crate::resolution::tests::{FLAKE_LOCK, TestHistory, TestNix, TestObserver, config};

use super::promote::Promotion;
use super::workspace::{DiagnosticStorePort, GitError};
use super::*;

const TEST_DRV: &str = "/nix/store/11111111111111111111111111111111-firefox.drv";

const CONFIG_TOML: &str = r#"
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
remote_cache_check = false

[packages]
mode = "explicit"
include = ["firefox"]
"#;

#[derive(Default)]
struct MemoryWorkspace {
    files: RefCell<BTreeMap<String, String>>,
    writes: RefCell<Vec<String>>,
    flake_writes: Cell<usize>,
    fail_nfu_write: bool,
    fail_flake_restore: bool,
    snapshot_intact: bool,
    commits: Cell<usize>,
    validated: Cell<bool>,
    head: String,
    dirty_files: Vec<PathBuf>,
    commit_subject: String,
    commit_changed: Vec<String>,
    has_parent: bool,
    commit_files: BTreeMap<(String, String), String>,
    validated_commit: RefCell<Option<String>>,
    recent_commits: Vec<String>,
    worktree_counter: Cell<usize>,
}

struct MemoryWorktree {
    path: PathBuf,
}

impl WorktreeHandle for MemoryWorktree {
    fn path(&self) -> &Path {
        &self.path
    }

    fn ensure_tracked_in_worktree(&self, _: &str) -> std::result::Result<(), GitError> {
        Ok(())
    }

    fn check_safe_path(&self, _: &Path) -> std::result::Result<(), GitError> {
        Ok(())
    }
}

type GitResult<T> = std::result::Result<T, GitError>;

fn workspace_error(message: &str) -> GitError {
    GitError::Message(message.to_string())
}

impl GitWorkspacePort for MemoryWorkspace {
    type Worktree = MemoryWorktree;
    type Snapshot = String;
    type RunLock = ();

    fn root(&self) -> &Path {
        Path::new("/base")
    }

    fn read_file(&self, path: &Path) -> GitResult<Option<String>> {
        Ok(self.files.borrow().get(path.to_str().unwrap()).cloned())
    }

    fn file_exists(&self, path: &Path) -> bool {
        self.files.borrow().contains_key(path.to_str().unwrap())
    }

    fn check_safe_path(&self, _: &Path) -> GitResult<()> {
        Ok(())
    }

    fn write_file(&self, path: &Path, value: &str) -> GitResult<()> {
        let name = path.to_str().unwrap().to_string();
        if name.starts_with("/base/") {
            self.writes.borrow_mut().push(name.clone());
            if self.fail_nfu_write && path.ends_with("nfu.lock") {
                return Err(workspace_error("failed to write nfu.lock"));
            }
            if path.ends_with("flake.lock") {
                let count = self.flake_writes.get();
                self.flake_writes.set(count + 1);
                if self.fail_flake_restore && count >= 1 {
                    return Err(workspace_error("failed to restore flake.lock"));
                }
            }
        }
        self.files.borrow_mut().insert(name, value.to_string());
        Ok(())
    }

    fn acquire_run_lock(&self) -> GitResult<Self::RunLock> {
        Ok(())
    }

    fn head_sha(&self) -> GitResult<String> {
        Ok(if self.head.is_empty() {
            "base".to_string()
        } else {
            self.head.clone()
        })
    }

    fn has_commits(&self) -> bool {
        true
    }

    fn ensure_index_clean(&self) -> GitResult<()> {
        Ok(())
    }

    fn dirty_tracked_files(&self) -> GitResult<Vec<PathBuf>> {
        Ok(self.dirty_files.clone())
    }

    fn read_ref(&self, _: &str) -> Option<String> {
        self.validated_commit.borrow().clone()
    }

    fn is_file_dirty(&self, path: &str) -> GitResult<bool> {
        Ok(self
            .dirty_files
            .iter()
            .any(|dirty| dirty == std::path::Path::new(path)))
    }

    fn is_tracked(&self, _: &str) -> bool {
        true
    }

    fn capture_snapshot(&self, _: &str) -> GitResult<Self::Snapshot> {
        self.head_sha()
    }

    fn snapshot_head<'a>(&self, snapshot: &'a Self::Snapshot) -> &'a str {
        snapshot.as_str()
    }

    fn verify_snapshot(&self, _: &Self::Snapshot, _: &str) -> GitResult<()> {
        if self.snapshot_intact {
            Ok(())
        } else {
            Err(workspace_error("snapshot changed during validation"))
        }
    }

    fn stage_and_commit(&self, _: &[&str], _: &str) -> GitResult<String> {
        self.commits.set(self.commits.get() + 1);
        Ok("candidate".to_string())
    }

    fn update_validated_ref(&self, _: &str, commit: &str) -> GitResult<()> {
        self.validated.set(true);
        *self.validated_commit.borrow_mut() = Some(commit.to_string());
        Ok(())
    }

    fn create_worktree(&self, commit: &str) -> GitResult<Self::Worktree> {
        let id = self.worktree_counter.get() + 1;
        self.worktree_counter.set(id);
        let wt_root = format!("/wt-{id}");
        let mut files = self.files.borrow_mut();
        for ((rev, rel), content) in &self.commit_files {
            if rev == commit {
                files.insert(format!("{wt_root}/{rel}"), content.clone());
            }
        }
        Ok(MemoryWorktree {
            path: PathBuf::from(wt_root),
        })
    }

    fn overlay_local_tracked_changes(
        &self,
        worktree: &Self::Worktree,
        paths: &[PathBuf],
    ) -> GitResult<()> {
        let mut files = self.files.borrow_mut();
        for rel in paths {
            if let Some(content) = files.get(&format!("/base/{}", rel.display())).cloned() {
                let dst = worktree.path().join(rel).to_str().unwrap().to_string();
                files.insert(dst, content);
            }
        }
        Ok(())
    }

    fn show_file_at(&self, commit: &str, path: &str) -> GitResult<Option<String>> {
        Ok(self
            .commit_files
            .get(&(commit.to_string(), path.to_string()))
            .cloned())
    }

    fn commit_subject(&self, _: &str) -> GitResult<String> {
        Ok(self.commit_subject.clone())
    }

    fn commit_changed_files(&self, _: &str) -> GitResult<Vec<String>> {
        Ok(self.commit_changed.clone())
    }

    fn rev_exists(&self, rev: &str) -> bool {
        rev == "HEAD^" && self.has_parent
    }

    fn recent_commits_with_distinct_lock(&self, _: usize) -> GitResult<Vec<String>> {
        Ok(self.recent_commits.clone())
    }
}

#[derive(Default)]
struct EmptyHistory {
    records: Vec<ApprovedBuildRecord>,
}

impl HistoryReadPort for EmptyHistory {
    fn last_working_primary(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> std::result::Result<Option<LastKnownGood>, HistoryError> {
        Ok(None)
    }

    fn latest_for_target(
        &self,
        _: &str,
    ) -> std::result::Result<Option<ApprovedBuildRecord>, HistoryError> {
        Ok(None)
    }
}

impl HistoryLedgerPort for EmptyHistory {
    fn append(&mut self, record: &ApprovedBuildRecord) -> std::result::Result<(), HistoryError> {
        self.records.push(record.clone());
        Ok(())
    }
}

type NixResult<T> = std::result::Result<T, NixFailure>;

#[derive(Default)]
struct MockNix<'a> {
    files: Option<&'a RefCell<BTreeMap<String, String>>>,
    updated_flake_lock: Option<String>,
    flake_update_error: Option<NixFailureKind>,
    dry_runs: RefCell<VecDeque<NixResult<DryRunPlan>>>,
    flake_checks: RefCell<VecDeque<NixResult<()>>>,
    builds: RefCell<VecDeque<NixResult<()>>>,
}

fn queue<T, const N: usize>(items: [T; N]) -> RefCell<VecDeque<T>> {
    RefCell::new(VecDeque::from(items))
}

fn nix_failure(kind: NixFailureKind) -> NixFailure {
    NixFailure {
        kind,
        command: "nix".to_string(),
        exit_code: Some(1),
        stdout: String::new(),
        stderr: "mock stderr".to_string(),
        summary: "mock diagnostic".to_string(),
    }
}

fn cache_miss() -> NixResult<DryRunPlan> {
    Ok(DryRunPlan {
        will_be_built: vec![TEST_DRV.to_string()],
        ..Default::default()
    })
}

impl FlakeInspectorPort for MockNix<'_> {
    fn flake_show_json(&self, _: &Path) -> NixResult<serde_json::Value> {
        Ok(serde_json::Value::Null)
    }

    fn flake_attr_names(&self, _: &Path, _: &str) -> NixResult<Vec<String>> {
        Ok(Vec::new())
    }

    fn flake_update(&self, cwd: &Path, _: &[String]) -> NixResult<()> {
        if let Some(kind) = self.flake_update_error {
            return Err(nix_failure(kind));
        }
        if let (Some(files), Some(lock)) = (self.files, &self.updated_flake_lock) {
            files.borrow_mut().insert(
                cwd.join("flake.lock").to_str().unwrap().to_string(),
                lock.clone(),
            );
        }
        Ok(())
    }
}

impl PackageDiscoveryPort for MockNix<'_> {
    fn preflight_target_eval(&self, _: &Path, _: &TargetConfig) -> NixResult<()> {
        Ok(())
    }

    fn try_eval_module_spec(
        &self,
        _: &Path,
        _: &TargetConfig,
    ) -> NixResult<Option<serde_json::Value>> {
        Ok(None)
    }

    fn discover_packages_via_module(
        &self,
        _: &Path,
        _: &TargetConfig,
    ) -> NixResult<Vec<ManagedPackage>> {
        unreachable!()
    }

    fn discover_packages_auto_standalone(
        &self,
        _: &Path,
        _: &TargetConfig,
        _: &str,
        _: &PackagesConfig,
    ) -> NixResult<Vec<ManagedPackage>> {
        unreachable!()
    }

    fn resolve_explicit_packages(
        &self,
        _: &Path,
        _: &TargetConfig,
        _: &PackagesConfig,
    ) -> NixResult<Vec<ManagedPackage>> {
        Ok(vec![ManagedPackage {
            attr: "firefox".to_string(),
            check_attr: "firefox".to_string(),
            allow_local_build: false,
            eval_ok: true,
            drv_path: TEST_DRV.to_string(),
            version: "1".to_string(),
        }])
    }
}

impl BuildProbePort for MockNix<'_> {
    fn eval_raw(&self, _: &Path, attr: &str) -> NixResult<String> {
        if attr.ends_with(".passthru.nfuRevision") {
            return Ok("base".into());
        }
        Ok(TEST_DRV.to_string())
    }

    fn dry_run_installables(&self, _: &Path, _: &[String]) -> NixResult<DryRunPlan> {
        self.dry_runs
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Ok(DryRunPlan::default()))
    }

    fn configured_substituters(&self, _: &Path) -> Vec<String> {
        vec!["https://cache.nixos.org".to_string()]
    }

    fn missing_remote_path(&self, _: &Path, _: &str, _: &[String]) -> NixResult<Option<String>> {
        Ok(None)
    }

    fn build_no_link(&self, _: &Path, _: &str, _: Option<&[String]>, _: bool) -> NixResult<()> {
        self.builds.borrow_mut().pop_front().unwrap_or(Ok(()))
    }

    fn flake_check(&self, _: &Path, _: bool) -> NixResult<()> {
        self.flake_checks.borrow_mut().pop_front().unwrap_or(Ok(()))
    }

    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String> {
        drvs.to_vec()
    }
}

fn base_flake() -> String {
    FLAKE_LOCK.replace("candidate", "base")
}

struct NoopReleaseArchive;

impl ReleaseArchivePort for NoopReleaseArchive {
    fn limit(&self) -> usize {
        10
    }

    fn describe(&self, _: &FlakeLock, input: &str) -> String {
        input.to_owned()
    }

    fn source(
        &self,
        _: &FlakeLock,
        _: &str,
        _: usize,
        _: &Path,
    ) -> std::result::Result<Option<LockedSource>, EvalDiag> {
        Ok(None)
    }

    fn metrics(&self) -> String {
        String::new()
    }
}

#[derive(Default)]
struct MemoryDiagnostics {
    content: RefCell<Option<String>>,
}

impl MemoryDiagnostics {
    fn contents(&self) -> Option<String> {
        self.content.borrow().clone()
    }
}

impl DiagnosticStorePort for MemoryDiagnostics {
    fn existing_path(&self) -> Option<PathBuf> {
        self.content
            .borrow()
            .as_ref()
            .map(|_| PathBuf::from("/git/nfu/last-failure.log"))
    }

    fn write(&self, content: &str) -> std::result::Result<PathBuf, String> {
        *self.content.borrow_mut() = Some(content.to_owned());
        Ok(PathBuf::from("/git/nfu/last-failure.log"))
    }

    fn clear(&self) {
        *self.content.borrow_mut() = None;
    }
}

fn deps<'a>(
    repo: &'a MemoryWorkspace,
    nix: &'a dyn NixToolchainPort,
    history: &'a mut dyn HistoryLedgerPort,
    diagnostics: &'a dyn DiagnosticStorePort,
) -> TransactionDeps<'a, MemoryWorkspace> {
    TransactionDeps {
        repo,
        nix,
        releases: &NoopReleaseArchive,
        history,
        observer: &TestObserver,
        diagnostics,
    }
}

fn workspace(snapshot_intact: bool, fail_nfu_write: bool) -> MemoryWorkspace {
    MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/flake.lock".to_string(), base_flake()),
            ("/base/nfu.lock".to_string(), "{}".to_string()),
        ])),
        snapshot_intact,
        fail_nfu_write,
        ..Default::default()
    }
}

fn rollback_workspace(fail_nfu_write: bool, fail_flake_restore: bool) -> MemoryWorkspace {
    let base_nfu = NfuLock::empty().to_pretty_string();
    MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/nfu.toml".to_string(), CONFIG_TOML.to_string()),
            ("/base/flake.lock".to_string(), FLAKE_LOCK.to_string()),
            ("/base/nfu.lock".to_string(), "{}".to_string()),
        ])),
        snapshot_intact: true,
        fail_nfu_write,
        fail_flake_restore,
        head: "head2222".to_string(),
        commit_subject: UPDATE_INPUTS_COMMIT_MSG.to_string(),
        commit_changed: vec!["flake.lock".to_string(), "nfu.lock".to_string()],
        has_parent: true,
        commit_files: BTreeMap::from([
            (("HEAD^".to_string(), "flake.lock".to_string()), base_flake()),
            (("HEAD^".to_string(), "nfu.lock".to_string()), base_nfu),
        ]),
        ..Default::default()
    }
}

fn run_workspace(head: &str, flake_lock: &str, validated: Option<&str>) -> MemoryWorkspace {
    let empty_nfu = NfuLock::empty().to_pretty_string();
    MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/nfu.toml".to_string(), CONFIG_TOML.to_string()),
            ("/base/flake.lock".to_string(), flake_lock.to_string()),
            ("/base/nfu.lock".to_string(), empty_nfu.clone()),
        ])),
        snapshot_intact: true,
        head: head.to_string(),
        commit_files: BTreeMap::from([
            (
                (head.to_string(), "flake.lock".to_string()),
                flake_lock.to_string(),
            ),
            ((head.to_string(), "nfu.lock".to_string()), empty_nfu),
        ]),
        validated_commit: RefCell::new(validated.map(str::to_string)),
        ..Default::default()
    }
}

fn retry_workspace() -> MemoryWorkspace {
    let empty_nfu = NfuLock::empty().to_pretty_string();
    let mut repo = run_workspace("head2222", FLAKE_LOCK, None);
    repo.recent_commits = vec!["head2222".to_string(), "prior1111".to_string()];
    repo.commit_files.insert(
        ("prior1111".to_string(), "flake.lock".to_string()),
        base_flake(),
    );
    repo.commit_files.insert(
        ("prior1111".to_string(), "nfu.lock".to_string()),
        empty_nfu,
    );
    repo
}

fn run_rollback(repo: &MemoryWorkspace, mode: RollbackMode) -> Result<RollbackReport> {
    let mut history = EmptyHistory::default();
    let diagnostics = MemoryDiagnostics::default();
    deps(repo, &TestNix::default(), &mut history, &diagnostics).rollback(&RollbackOptions {
        mode,
        target: None,
        no_commit: false,
    })
}

fn promote(repo: &MemoryWorkspace, candidate_bytes: &str) -> Result<RunReport> {
    promote_with_history(repo, candidate_bytes, &mut TestHistory::default())
}

fn promote_with_history(
    repo: &MemoryWorkspace,
    candidate_bytes: &str,
    history: &mut TestHistory,
) -> Result<RunReport> {
    let config = config(false);
    let target = config.select_target(None).unwrap();
    let candidate = candidate_bytes.parse().unwrap();
    let snapshot = "base".to_string();
    let diagnostics = MemoryDiagnostics::default();
    let eval = CandidateEvalResult {
        policy: config.fallback_policy(),
        packages: Vec::new(),
        selected_overrides: BTreeMap::new(),
        planned_local_builds: Vec::new(),
    };
    deps(repo, &TestNix::default(), history, &diagnostics).promote_validated_result(Promotion {
        config: &config,
        target,
        snapshot: &snapshot,
        old_nfu_lock: &NfuLock::empty(),
        old_overrides: &BTreeMap::new(),
        candidate_bytes,
        candidate_lock: &candidate,
        eval: &eval,
        input_diffs: Vec::new(),
        no_commit: false,
        has_unrelated_dirty: false,
        baseline_ref_updated: false,
        action: "update",
        notes: Vec::new(),
    })
}

#[test]
fn missing_primary_aborts_before_writing_flake_lock() {
    let repo = workspace(true, false);
    let missing_primary = FLAKE_LOCK.replace("nixpkgs", "outro");
    assert!(promote(&repo, &missing_primary).is_err());
    assert!(repo.writes.borrow().is_empty());
    assert_eq!(repo.commits.get(), 0);
    assert!(!repo.validated.get());
}

#[test]
fn nfu_lock_write_failure_restores_flake_lock() {
    let repo = workspace(true, true);
    let before = repo.files.borrow().clone();
    let error = promote(&repo, FLAKE_LOCK).unwrap_err();
    assert!(error.to_string().contains("failed to write nfu.lock"));
    assert_eq!(*repo.files.borrow(), before);
    assert_eq!(
        *repo.writes.borrow(),
        ["/base/flake.lock", "/base/nfu.lock", "/base/flake.lock"]
    );
    assert_eq!(repo.commits.get(), 0);
    assert!(!repo.validated.get());
}

#[test]
fn snapshot_change_aborts_promotion() {
    let repo = workspace(false, false);
    let error = promote(&repo, FLAKE_LOCK).unwrap_err();
    assert!(error.to_string().contains("snapshot changed"));
    assert!(repo.writes.borrow().is_empty());
    assert_eq!(repo.commits.get(), 0);
    assert!(!repo.validated.get());
}

#[test]
fn history_failure_prevents_advancing_validated_ref() {
    let repo = workspace(true, false);
    let mut history = TestHistory::default();
    history.fail_append = true;
    let err = promote_with_history(&repo, FLAKE_LOCK, &mut history).unwrap_err();
    assert!(matches!(err, TransactionError::History(_)));
    assert_eq!(repo.commits.get(), 1);
    assert!(!repo.validated.get());
}

#[test]
fn rollback_all_restores_flake_lock_when_nfu_write_fails() {
    let repo = rollback_workspace(true, false);
    let before = repo.files.borrow().clone();
    let error = run_rollback(&repo, RollbackMode::All).unwrap_err();
    assert!(matches!(error, TransactionError::Workspace(_)));
    assert!(error.to_string().contains("failed to write nfu.lock"));
    assert_eq!(*repo.files.borrow(), before);
    assert_eq!(
        *repo.writes.borrow(),
        ["/base/flake.lock", "/base/nfu.lock", "/base/flake.lock"]
    );
    assert_eq!(repo.commits.get(), 0);
}

#[test]
fn rollback_all_preserves_both_errors_when_restore_also_fails() {
    let repo = rollback_workspace(true, true);
    let error = run_rollback(&repo, RollbackMode::All).unwrap_err();
    assert!(matches!(error, TransactionError::RestoreFlakeLock { .. }));
    let message = error.to_string();
    assert!(message.contains("failed to write nfu.lock"));
    assert!(message.contains("failed to restore flake.lock"));
    assert_eq!(
        *repo.writes.borrow(),
        ["/base/flake.lock", "/base/nfu.lock", "/base/flake.lock"]
    );
    assert_eq!(repo.commits.get(), 0);
}

#[test]
fn rollback_input_nixpkgs_restores_flake_lock_when_nfu_write_fails() {
    let repo = rollback_workspace(true, false);
    let before = repo.files.borrow().clone();
    let error = run_rollback(&repo, RollbackMode::Input("nixpkgs".to_string())).unwrap_err();
    assert!(matches!(error, TransactionError::Workspace(_)));
    assert!(error.to_string().contains("failed to write nfu.lock"));
    assert_eq!(*repo.files.borrow(), before);
    assert_eq!(
        *repo.writes.borrow(),
        ["/base/flake.lock", "/base/nfu.lock", "/base/flake.lock"]
    );
    assert_eq!(repo.commits.get(), 0);
}

#[test]
fn update_no_commit_uses_in_memory_baseline_without_persisting_ref_or_history() {
    let repo = run_workspace("base1111", &base_flake(), None);
    let nix = MockNix {
        files: Some(&repo.files),
        updated_flake_lock: Some(FLAKE_LOCK.to_string()),
        dry_runs: queue([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ]),
        ..Default::default()
    };
    let mut history = EmptyHistory::default();
    let diagnostics = MemoryDiagnostics::default();

    let report = deps(&repo, &nix, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: None,
            inputs: Vec::new(),
            no_commit: true,
            verbose: false,
        })
        .unwrap();

    assert!(!report.validated_ref_updated);
    assert!(report.committed_sha.is_none());
    assert!(report.promoted);
    assert!(!repo.validated.get());
    assert!(repo.validated_commit.borrow().is_none());
    assert_eq!(repo.commits.get(), 0);
    assert!(history.records.is_empty());
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("--no-commit: validated ref and history were left unchanged"))
    );
    assert!(matches!(
        &report.active_overrides["firefox"].source,
        OverrideSource::LastKnownGood {
            locked,
            approved_commit
        } if locked.rev() == Some("base") && approved_commit.as_deref() == Some("base1111")
    ));
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn retry_no_commit_recovery_guidance_leaves_ref_and_history_unchanged() {
    let repo = retry_workspace();
    let nix = MockNix {
        dry_runs: queue([Ok(DryRunPlan::default())]),
        flake_checks: queue([Err(nix_failure(NixFailureKind::EvalOrBuildFailure)), Ok(())]),
        builds: queue([Ok(())]),
        ..Default::default()
    };
    let mut history = EmptyHistory::default();
    let diagnostics = MemoryDiagnostics::default();

    let error = deps(&repo, &nix, &mut history, &diagnostics)
        .retry(&RetryOptions {
            target: None,
            no_commit: true,
            verbose: false,
        })
        .unwrap_err();

    assert!(matches!(error, TransactionError::Failure(_)));
    assert!(
        error.to_string().contains(
            "Verified recovery baseline found at prior1111 (--no-commit: validated ref left unchanged)"
        )
    );
    assert!(!repo.validated.get());
    assert!(repo.validated_commit.borrow().is_none());
    assert!(history.records.is_empty());
}

#[test]
fn interrupted_plan_returns_interrupted_without_touching_failure_log() {
    let diagnostics = MemoryDiagnostics::default();
    let repo = run_workspace("base1111", &base_flake(), Some("base1111"));
    let mut history = EmptyHistory::default();

    for nix in [
        MockNix {
            flake_update_error: Some(NixFailureKind::Interrupted),
            ..Default::default()
        },
        MockNix {
            dry_runs: queue([Err(nix_failure(NixFailureKind::Interrupted))]),
            ..Default::default()
        },
    ] {
        let err = deps(&repo, &nix, &mut history, &diagnostics)
            .plan(&PlanOptions {
                target: None,
                inputs: Vec::new(),
                verbose: false,
            })
            .unwrap_err();
        assert!(matches!(err, TransactionError::Interrupted));
        assert!(diagnostics.existing_path().is_none());
    }
}

#[test]
fn interrupted_update_returns_interrupted_without_overwriting_failure_log() {
    let diagnostics = MemoryDiagnostics::default();
    let sentinel = "previous failure log\n";
    diagnostics.write(sentinel).unwrap();

    let repo = run_workspace("base1111", &base_flake(), Some("base1111"));
    let mut history = EmptyHistory::default();

    for nix in [
        MockNix {
            flake_update_error: Some(NixFailureKind::Interrupted),
            ..Default::default()
        },
        MockNix {
            dry_runs: queue([Err(nix_failure(NixFailureKind::Interrupted))]),
            ..Default::default()
        },
        MockNix {
            dry_runs: queue([Ok(DryRunPlan::default())]),
            flake_checks: queue([Err(nix_failure(NixFailureKind::Interrupted))]),
            ..Default::default()
        },
    ] {
        let err = deps(&repo, &nix, &mut history, &diagnostics)
            .update(&UpdateOptions {
                target: None,
                inputs: Vec::new(),
                no_commit: false,
                verbose: false,
            })
            .unwrap_err();
        assert!(matches!(err, TransactionError::Interrupted));
        assert_eq!(diagnostics.contents().as_deref(), Some(sentinel));
    }
}

#[test]
fn interrupted_retry_returns_interrupted_without_overwriting_failure_log() {
    let diagnostics = MemoryDiagnostics::default();
    let sentinel = "previous failure log\n";
    diagnostics.write(sentinel).unwrap();

    let repo = retry_workspace();
    let mut history = EmptyHistory::default();
    let opts = RetryOptions {
        target: None,
        no_commit: false,
        verbose: false,
    };

    for nix in [
        MockNix {
            dry_runs: queue([Err(nix_failure(NixFailureKind::Interrupted))]),
            ..Default::default()
        },
        MockNix {
            dry_runs: queue([Ok(DryRunPlan::default())]),
            flake_checks: queue([Err(nix_failure(NixFailureKind::Interrupted))]),
            ..Default::default()
        },
    ] {
        let err = deps(&repo, &nix, &mut history, &diagnostics)
            .retry(&opts)
            .unwrap_err();
        assert!(matches!(err, TransactionError::Interrupted));
        assert_eq!(diagnostics.contents().as_deref(), Some(sentinel));
    }

    // Interruption during recovery guidance also propagates TransactionError::Interrupted.
    let nix_recovery = MockNix {
        dry_runs: queue([Ok(DryRunPlan::default())]),
        flake_checks: queue([
            Err(nix_failure(NixFailureKind::EvalOrBuildFailure)),
            Err(nix_failure(NixFailureKind::Interrupted)),
        ]),
        ..Default::default()
    };
    let err = deps(&repo, &nix_recovery, &mut history, &diagnostics)
        .retry(&opts)
        .unwrap_err();
    assert!(matches!(err, TransactionError::Interrupted));
}

#[test]
fn shell_quote_preserves_simple_args_and_quotes_special_characters() {
    assert_eq!(
        shell_quote("/tmp/nfu-recovery-2012db85#nixosConfigurations.lambda.config.system.build.toplevel"),
        "/tmp/nfu-recovery-2012db85#nixosConfigurations.lambda.config.system.build.toplevel"
    );
    assert_eq!(
        shell_quote("/tmp/nfu-recovery-0f6e9d9b#homeConfigurations.\"erik@lambda\".activationPackage"),
        "'/tmp/nfu-recovery-0f6e9d9b#homeConfigurations.\"erik@lambda\".activationPackage'"
    );
    assert_eq!(
        shell_quote("locks/my file's.lock"),
        "'locks/my file'\\''s.lock'"
    );
}

#[test]
fn validate_update_inputs_rejects_empty_and_flag_like_values() {
    assert!(validate_update_inputs(&["nixpkgs".to_string(), "foo/bar".to_string()]).is_ok());
    for bad in ["", "   ", "-v", "--version", "--option"] {
        let err = validate_update_inputs(&[bad.to_string()]).expect_err("must reject");
        assert!(err.to_string().contains("invalid input name"), "{err}");
    }
}

#[test]
fn rollback_input_restores_nfu_lock_when_overrides_reference_input_despite_toml_drift() {
    let base_nfu = r#"{
  "overrides": {
    "firefox": {
      "source": "input",
      "input": "nixpkgs-stable",
      "reason": "cache-miss"
    }
  },
  "version": 1
}
"#;
    let config_no_secondary = CONFIG_TOML.replace("secondary = \"nixpkgs-stable\"", "secondary = \"\"");
    let repo = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/nfu.toml".to_string(), config_no_secondary),
            ("/base/flake.lock".to_string(), FLAKE_LOCK.to_string()),
            ("/base/nfu.lock".to_string(), NfuLock::empty().to_pretty_string()),
        ])),
        snapshot_intact: true,
        head: "head2222".to_string(),
        commit_subject: UPDATE_INPUTS_COMMIT_MSG.to_string(),
        commit_changed: vec!["flake.lock".to_string(), "nfu.lock".to_string()],
        has_parent: true,
        commit_files: BTreeMap::from([
            (
                ("HEAD^".to_string(), "flake.lock".to_string()),
                FLAKE_LOCK
                    .replace(
                        "\"nixpkgs\": \"nixpkgs\"",
                        "\"nixpkgs\": \"nixpkgs\", \"nixpkgs-stable\": \"nixpkgs-stable\"",
                    )
                    .replace(
                        "\"nixpkgs\": {",
                        "\"nixpkgs-stable\": {\"locked\": {\"type\": \"github\", \"owner\": \"NixOS\", \"repo\": \"nixpkgs\", \"rev\": \"stable-old\", \"narHash\": \"sha256-old=\"}}, \"nixpkgs\": {",
                    ),
            ),
            (("HEAD^".to_string(), "nfu.lock".to_string()), base_nfu.to_string()),
        ]),
        ..Default::default()
    };
    let report = run_rollback(&repo, RollbackMode::Input("nixpkgs-stable".to_string())).unwrap();
    assert_eq!(report.mode, "committed");
    assert_eq!(repo.files.borrow()["/base/nfu.lock"], base_nfu);
}

#[test]
fn successful_promotion_clears_stale_diagnostic_log() {
    let diagnostics = MemoryDiagnostics::default();
    diagnostics.write("old failure\n").unwrap();
    assert!(diagnostics.existing_path().is_some());

    let repo = workspace(true, false);
    let config = config(false);
    let target = config.select_target(None).unwrap();
    let candidate = FLAKE_LOCK.parse().unwrap();
    let snapshot = "base".to_string();
    let eval = CandidateEvalResult {
        policy: config.fallback_policy(),
        packages: Vec::new(),
        selected_overrides: BTreeMap::new(),
        planned_local_builds: Vec::new(),
    };
    let mut history = TestHistory::default();
    deps(&repo, &TestNix::default(), &mut history, &diagnostics)
        .promote_validated_result(Promotion {
            config: &config,
            target,
            snapshot: &snapshot,
            old_nfu_lock: &NfuLock::empty(),
            old_overrides: &BTreeMap::new(),
            candidate_bytes: FLAKE_LOCK,
            candidate_lock: &candidate,
            eval: &eval,
            input_diffs: Vec::new(),
            no_commit: true,
            has_unrelated_dirty: false,
            baseline_ref_updated: false,
            action: "retry",
            notes: Vec::new(),
        })
        .unwrap();
    assert!(diagnostics.existing_path().is_none());
}
