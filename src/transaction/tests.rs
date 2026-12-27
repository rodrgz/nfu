use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use crate::history::{
    ApprovedBuildRecord, HistoryCommitError, HistoryError, HistoryLedgerPort, HistoryReadPort,
    LastKnownGood, PreparedHistoryAppend,
};
use crate::lockfile::{FlakeLock, LockedSource, NfuLock, OverrideSource};
use crate::policy::{ManagedPackage, PackagesConfig, TargetConfig};
use crate::resolution::tests::{FLAKE_LOCK, TestHistory, TestNix, TestObserver, config};
use crate::resolution::{
    BuildProbePort, CandidateEvalResult, DryRunPlan, EvalDiag, FlakeInspectorPort, NixFailure,
    NixFailureKind, NixToolchainPort, PackageDiscoveryPort, ReleaseArchivePort,
};
use crate::shared::fs_atomic::FsError;

use super::promote::{Promotion, build_history_record, write_lock_pair};
use super::workspace::{
    DiagnosticStorePort, GitError, GitWorkspacePort, TrackedFileChange, WorktreeHandle,
};
use super::{
    PlanOptions, Result, RetryOptions, RollbackMode, RollbackOptions, RollbackOutcomeMode,
    RollbackReport, RunAction, RunReport, TransactionDeps, TransactionError, UpdateOptions,
    validate_update_inputs,
};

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
    fail_flake_remove: bool,
    concurrent_flake_on_nfu_write: Option<String>,
    snapshot_intact: bool,
    head: String,
    dirty_files: Vec<PathBuf>,
    last_lock_commit: Option<String>,
    has_parent: bool,
    commit_files: BTreeMap<(String, String), String>,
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
            if path.ends_with("nfu.lock")
                && let Some(external) = &self.concurrent_flake_on_nfu_write
            {
                self.files
                    .borrow_mut()
                    .insert("/base/flake.lock".to_string(), external.clone());
            }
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

    fn remove_file(&self, path: &Path) -> GitResult<()> {
        let name = path.to_str().unwrap().to_string();
        if self.fail_flake_remove && path.ends_with("flake.lock") {
            return Err(workspace_error("failed to remove flake.lock"));
        }
        self.files.borrow_mut().remove(&name);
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

    fn dirty_tracked_files(&self) -> GitResult<Vec<TrackedFileChange>> {
        Ok(self
            .dirty_files
            .iter()
            .cloned()
            .map(TrackedFileChange::MirrorFromWorktree)
            .collect())
    }

    fn is_file_dirty(&self, path: &str) -> GitResult<bool> {
        Ok(self
            .dirty_files
            .iter()
            .any(|dirty| dirty == std::path::Path::new(path)))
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
        changes: &[TrackedFileChange],
    ) -> GitResult<()> {
        let mut files = self.files.borrow_mut();
        for change in changes {
            match change {
                TrackedFileChange::RemoveFromIndex(rel) => {
                    let dst = worktree.path().join(rel).to_str().unwrap().to_string();
                    files.remove(&dst);
                }
                TrackedFileChange::MirrorFromWorktree(rel) => {
                    if let Some(content) = files.get(&format!("/base/{}", rel.display())).cloned() {
                        let dst = worktree.path().join(rel).to_str().unwrap().to_string();
                        files.insert(dst, content);
                    }
                }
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

    fn last_commit_touching(&self, _: &[&str]) -> GitResult<Option<String>> {
        Ok(self.last_lock_commit.clone())
    }

    fn rev_exists(&self, rev: &str) -> bool {
        rev.ends_with('^') && self.has_parent
    }
}

#[derive(Clone, Copy)]
enum CommitFailureKind {
    WriteCleanRollback,
    WriteDirtyRollback,
    Sync,
}

#[derive(Default)]
struct MemoryHistory {
    records: Vec<ApprovedBuildRecord>,
    fail_prepare: bool,
    commit_failure: Option<CommitFailureKind>,
}

impl HistoryReadPort for MemoryHistory {
    fn last_working_primary(
        &self,
        target: &str,
        primary: &str,
        package: &str,
    ) -> std::result::Result<Option<LastKnownGood>, HistoryError> {
        for rec in self.records.iter().rev() {
            if rec.target == target
                && rec.primary_input == primary
                && let Some(entry) = rec.packages.get(package)
                && let Some(approved) = rec.approved_primary(entry)
            {
                return Ok(Some(approved));
            }
        }
        Ok(None)
    }

    fn latest_for_target(
        &self,
        target: &str,
    ) -> std::result::Result<Option<ApprovedBuildRecord>, HistoryError> {
        Ok(self
            .records
            .iter()
            .rev()
            .find(|r| r.target == target)
            .cloned())
    }
}

impl HistoryLedgerPort for MemoryHistory {
    fn prepare_append(&mut self) -> std::result::Result<PreparedHistoryAppend, HistoryError> {
        if self.fail_prepare {
            return Err(HistoryError::Invalid("read-only history".to_string()));
        }
        Ok(PreparedHistoryAppend::noop())
    }

    fn commit_append(
        &mut self,
        _: PreparedHistoryAppend,
        record: &ApprovedBuildRecord,
    ) -> std::result::Result<(), HistoryCommitError> {
        match self.commit_failure.take() {
            Some(CommitFailureKind::WriteCleanRollback) => Err(HistoryCommitError::Write {
                path: PathBuf::from(".git/nfu/history.jsonl"),
                write_error: FsError::new(
                    "write",
                    ".git/nfu/history.jsonl",
                    std::io::Error::other("disk full"),
                ),
                rollback_error: None,
            }),
            Some(CommitFailureKind::WriteDirtyRollback) => Err(HistoryCommitError::Write {
                path: PathBuf::from(".git/nfu/history.jsonl"),
                write_error: FsError::new(
                    "write",
                    ".git/nfu/history.jsonl",
                    std::io::Error::other("disk full"),
                ),
                rollback_error: Some(FsError::new(
                    "truncate",
                    ".git/nfu/history.jsonl",
                    std::io::Error::other("truncate failed"),
                )),
            }),
            Some(CommitFailureKind::Sync) => Err(HistoryCommitError::Sync(FsError::new(
                "fsync",
                ".git/nfu/history.jsonl",
                std::io::Error::other("fsync failed"),
            ))),
            None => {
                self.records.push(record.clone());
                Ok(())
            }
        }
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

    fn write(&self, content: &str) -> std::result::Result<PathBuf, FsError> {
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
    let base_nfu = NfuLock::empty().to_pretty_string().unwrap();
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
        last_lock_commit: Some("head2222".to_string()),
        has_parent: true,
        commit_files: BTreeMap::from([
            (
                ("HEAD".to_string(), "flake.lock".to_string()),
                FLAKE_LOCK.to_string(),
            ),
            (
                ("head2222^".to_string(), "flake.lock".to_string()),
                base_flake(),
            ),
            (("head2222^".to_string(), "nfu.lock".to_string()), base_nfu),
        ]),
        ..Default::default()
    }
}

fn run_workspace(head: &str, flake_lock: &str) -> MemoryWorkspace {
    let empty_nfu = NfuLock::empty().to_pretty_string().unwrap();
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
        ..Default::default()
    }
}

fn seeded_history(target: &str) -> MemoryHistory {
    let mut history = MemoryHistory::default();
    let base: FlakeLock = base_flake().parse().unwrap();
    history.records.push(ApprovedBuildRecord {
        schema_version: 1,
        validated_at: "2026-12-26T00:00:00Z".to_string(),
        target: target.to_string(),
        commit: None,
        primary_input: "nixpkgs".to_string(),
        primary_locked: base.root_input_locked("nixpkgs").unwrap(),
        packages: BTreeMap::new(),
    });
    history
}

fn run_rollback(repo: &MemoryWorkspace, mode: RollbackMode) -> Result<RollbackReport> {
    let mut history = MemoryHistory::default();
    let diagnostics = MemoryDiagnostics::default();
    deps(repo, &TestNix::default(), &mut history, &diagnostics)
        .rollback(&RollbackOptions { mode, target: None })
}

fn promote(repo: &MemoryWorkspace, candidate_bytes: &str) -> Result<RunReport> {
    promote_with_history(repo, candidate_bytes, &mut TestHistory::default())
}

fn promote_with_history(
    repo: &MemoryWorkspace,
    candidate_bytes: &str,
    history: &mut TestHistory,
) -> Result<RunReport> {
    let config = config();
    let target = config.select_target(None).unwrap();
    let candidate = candidate_bytes.parse().unwrap();
    let snapshot = "base".to_string();
    let diagnostics = MemoryDiagnostics::default();
    let eval = CandidateEvalResult {
        policy: config.fallback_policy(),
        packages: Vec::new(),
        verified_primary_packages: std::collections::BTreeSet::new(),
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
        action: RunAction::Update,
        notes: Vec::new(),
    })
}

#[test]
fn missing_primary_aborts_before_writing_flake_lock() {
    let repo = workspace(true, false);
    let missing_primary = FLAKE_LOCK.replace("nixpkgs", "outro");
    assert!(promote(&repo, &missing_primary).is_err());
    assert!(repo.writes.borrow().is_empty());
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
}

#[test]
fn snapshot_change_aborts_promotion() {
    let repo = workspace(false, false);
    let error = promote(&repo, FLAKE_LOCK).unwrap_err();
    assert!(error.to_string().contains("snapshot changed"));
    assert!(repo.writes.borrow().is_empty());
}

#[test]
fn history_failure_propagates_without_clearing_diagnostics() {
    let repo = workspace(true, false);
    let diagnostics = MemoryDiagnostics::default();
    diagnostics.write("existing failure\n").unwrap();
    let config = config();
    let target = config.select_target(None).unwrap();
    let candidate = FLAKE_LOCK.parse().unwrap();
    let snapshot = "base".to_string();
    let eval = CandidateEvalResult {
        policy: config.fallback_policy(),
        packages: Vec::new(),
        verified_primary_packages: std::collections::BTreeSet::new(),
        selected_overrides: BTreeMap::new(),
        planned_local_builds: Vec::new(),
    };
    let mut history = TestHistory::default();
    history.fail_append = true;
    let err = deps(&repo, &TestNix::default(), &mut history, &diagnostics)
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
            action: RunAction::Update,
            notes: Vec::new(),
        })
        .unwrap_err();
    assert!(matches!(err, TransactionError::History(_)));
    assert!(diagnostics.existing_path().is_some());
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
}

#[test]
fn update_persists_baseline_history_and_resolves_last_known_good_without_committing() {
    let repo = run_workspace("base1111", &base_flake());
    let nix = MockNix {
        files: Some(&repo.files),
        updated_flake_lock: Some(FLAKE_LOCK.to_string()),
        dry_runs: queue([cache_miss(), cache_miss(), Ok(DryRunPlan::default())]),
        ..Default::default()
    };
    let mut history = MemoryHistory::default();
    let diagnostics = MemoryDiagnostics::default();

    let report = deps(&repo, &nix, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: None,
            inputs: Vec::new(),
            verbose: false,
        })
        .unwrap();

    assert!(report.promoted);
    assert_eq!(history.records.len(), 2);
    assert!(history.records.iter().all(|r| r.commit.is_none()));
    assert!(matches!(
        &report.active_overrides["firefox"].source,
        OverrideSource::LastKnownGood {
            locked,
            approved_commit
        } if locked.rev() == Some("base") && approved_commit.is_none()
    ));
    assert!(nix.dry_runs.borrow().is_empty());
}

#[test]
fn retry_failure_leaves_working_tree_intact_and_saves_diagnostic() {
    let repo = run_workspace("head2222", FLAKE_LOCK);
    let nix = MockNix {
        dry_runs: queue([Ok(DryRunPlan::default())]),
        flake_checks: queue([Err(nix_failure(NixFailureKind::EvalOrBuildFailure))]),
        ..Default::default()
    };
    let mut history = MemoryHistory::default();
    let diagnostics = MemoryDiagnostics::default();

    let error = deps(&repo, &nix, &mut history, &diagnostics)
        .retry(&RetryOptions {
            target: None,
            verbose: false,
        })
        .unwrap_err();

    assert!(matches!(error, TransactionError::Failure(_)));
    assert!(error.to_string().contains("Working directory"));
    assert!(diagnostics.existing_path().is_some());
    assert!(history.records.is_empty());
}

#[test]
fn interrupted_plan_returns_interrupted_without_touching_failure_log() {
    let diagnostics = MemoryDiagnostics::default();
    let repo = run_workspace("base1111", &base_flake());
    let mut history = seeded_history("lambda");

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

    let repo = run_workspace("base1111", &base_flake());
    let mut history = seeded_history("lambda");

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

    let repo = run_workspace("head2222", FLAKE_LOCK);
    let mut history = seeded_history("lambda");
    let opts = RetryOptions {
        target: None,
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
    let config_no_secondary =
        CONFIG_TOML.replace("secondary = \"nixpkgs-stable\"", "secondary = \"\"");
    let repo = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/nfu.toml".to_string(), config_no_secondary),
            ("/base/flake.lock".to_string(), FLAKE_LOCK.to_string()),
            ("/base/nfu.lock".to_string(), NfuLock::empty().to_pretty_string().unwrap()),
        ])),
        snapshot_intact: true,
        head: "head2222".to_string(),
        last_lock_commit: Some("head2222".to_string()),
        has_parent: true,
        commit_files: BTreeMap::from([
            (("HEAD".to_string(), "flake.lock".to_string()), FLAKE_LOCK.to_string()),
            (
                ("head2222^".to_string(), "flake.lock".to_string()),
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
            (("head2222^".to_string(), "nfu.lock".to_string()), base_nfu.to_string()),
        ]),
        ..Default::default()
    };
    let report = run_rollback(&repo, RollbackMode::Input("nixpkgs-stable".to_string())).unwrap();
    assert_eq!(report.mode, RollbackOutcomeMode::PreviousLock);
    assert_eq!(repo.files.borrow()["/base/nfu.lock"], base_nfu);
}

#[test]
fn successful_promotion_clears_stale_diagnostic_log() {
    let diagnostics = MemoryDiagnostics::default();
    diagnostics.write("old failure\n").unwrap();
    assert!(diagnostics.existing_path().is_some());

    let repo = workspace(true, false);
    let config = config();
    let target = config.select_target(None).unwrap();
    let candidate = FLAKE_LOCK.parse().unwrap();
    let snapshot = "base".to_string();
    let eval = CandidateEvalResult {
        policy: config.fallback_policy(),
        packages: Vec::new(),
        verified_primary_packages: std::collections::BTreeSet::new(),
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
            action: RunAction::Retry,
            notes: Vec::new(),
        })
        .unwrap();
    assert!(diagnostics.existing_path().is_none());
}

#[test]
fn build_history_record_requires_resolvable_input_override() {
    use crate::history::PackageSource;
    use crate::lockfile::{OverrideEntry, OverrideReason};
    use crate::resolution::tests::FLAKE_LOCK_WITH_SECONDARY;

    let flake_lock: FlakeLock = FLAKE_LOCK_WITH_SECONDARY.parse().unwrap();
    let primary_locked = flake_lock.root_input_locked("nixpkgs").unwrap();
    let packages = vec![ManagedPackage {
        attr: "editor".to_string(),
        check_attr: "check".to_string(),
        allow_local_build: false,
        eval_ok: true,
        drv_path: TEST_DRV.to_string(),
        version: "1.0".to_string(),
    }];

    let valid_overrides = BTreeMap::from([(
        "editor".to_string(),
        OverrideEntry {
            source: OverrideSource::Input {
                input: "nixpkgs-stable".to_string(),
            },
            reason: OverrideReason::CacheMiss,
            detail: String::new(),
            candidate_nixpkgs_rev: None,
        },
    )]);
    let record = build_history_record(
        "lambda",
        None,
        "nixpkgs",
        primary_locked.clone(),
        &flake_lock,
        &packages,
        &valid_overrides,
    )
    .expect("valid input override must build history record");
    let entry = &record.packages["editor"];
    assert_eq!(entry.source, PackageSource::Input);
    assert_eq!(entry.input.as_deref(), Some("nixpkgs-stable"));
    assert_eq!(
        entry.locked,
        Some(flake_lock.root_input_locked("nixpkgs-stable").unwrap())
    );

    let missing_overrides = BTreeMap::from([(
        "editor".to_string(),
        OverrideEntry {
            source: OverrideSource::Input {
                input: "absent".to_string(),
            },
            reason: OverrideReason::CacheMiss,
            detail: String::new(),
            candidate_nixpkgs_rev: None,
        },
    )]);
    let err = build_history_record(
        "lambda",
        None,
        "nixpkgs",
        primary_locked,
        &flake_lock,
        &packages,
        &missing_overrides,
    )
    .expect_err("unresolvable input override must error");
    assert!(err.to_string().contains("absent"), "{err}");
}

#[test]
fn write_lock_pair_recovery_handles_present_absent_concurrent_and_dual_errors() {
    // 1. Originally Present("old") + nfu.lock write error -> restores "old".
    let repo = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/flake.lock".to_string(), "old".to_string()),
            ("/base/nfu.lock".to_string(), "old-nfu".to_string()),
        ])),
        snapshot_intact: true,
        fail_nfu_write: true,
        ..Default::default()
    };
    let err = write_lock_pair(&repo, None, "nfu.lock", Some("new"), Some("new-nfu"))
        .err()
        .expect("nfu write failure must error");
    assert!(err.to_string().contains("failed to write nfu.lock"));
    assert_eq!(repo.files.borrow()["/base/flake.lock"], "old");

    // 2. Originally Absent + nfu.lock write error -> removes recreated flake.lock.
    let repo = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([(
            "/base/nfu.lock".to_string(),
            "old-nfu".to_string(),
        )])),
        snapshot_intact: true,
        fail_nfu_write: true,
        ..Default::default()
    };
    let err = write_lock_pair(&repo, None, "nfu.lock", Some("new"), Some("new-nfu"))
        .err()
        .expect("nfu write failure must error");
    assert!(err.to_string().contains("failed to write nfu.lock"));
    assert!(!repo.files.borrow().contains_key("/base/flake.lock"));

    // 3. External concurrent edit to flake.lock between writes -> preserved with dual notice.
    let repo = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/flake.lock".to_string(), "old".to_string()),
            ("/base/nfu.lock".to_string(), "old-nfu".to_string()),
        ])),
        snapshot_intact: true,
        fail_nfu_write: true,
        concurrent_flake_on_nfu_write: Some("external".to_string()),
        ..Default::default()
    };
    let err = write_lock_pair(&repo, None, "nfu.lock", Some("new"), Some("new-nfu"))
        .err()
        .expect("concurrent edit recovery must error");
    assert!(matches!(
        err,
        TransactionError::ConcurrentFlakeLockRecovery { .. }
    ));
    let msg = err.to_string();
    assert!(msg.contains("failed to write nfu.lock"), "{msg}");
    assert!(msg.contains("concurrently"), "{msg}");
    assert_eq!(repo.files.borrow()["/base/flake.lock"], "external");

    // 4. Recovery unlink fails -> dual error reporting both write and recovery errors.
    let repo = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([(
            "/base/nfu.lock".to_string(),
            "old-nfu".to_string(),
        )])),
        snapshot_intact: true,
        fail_nfu_write: true,
        fail_flake_remove: true,
        ..Default::default()
    };
    let err = write_lock_pair(&repo, None, "nfu.lock", Some("new"), Some("new-nfu"))
        .err()
        .expect("failed recovery must return dual error");
    assert!(matches!(err, TransactionError::RestoreFlakeLock { .. }));
    let msg = err.to_string();
    assert!(msg.contains("failed to write nfu.lock"), "{msg}");
    assert!(msg.contains("failed to remove flake.lock"), "{msg}");
}

#[test]
fn prepare_append_failure_aborts_before_writing_locks() {
    let repo = workspace(true, false);
    let before = repo.files.borrow().clone();
    let mut history = MemoryHistory {
        fail_prepare: true,
        ..Default::default()
    };
    let cfg = config();
    let target = cfg.select_target(None).unwrap();
    let candidate = FLAKE_LOCK.parse().unwrap();
    let snapshot = "base".to_string();
    let eval = CandidateEvalResult {
        policy: cfg.fallback_policy(),
        packages: Vec::new(),
        verified_primary_packages: std::collections::BTreeSet::new(),
        selected_overrides: BTreeMap::new(),
        planned_local_builds: Vec::new(),
    };
    let diagnostics = MemoryDiagnostics::default();
    let err = deps(&repo, &TestNix::default(), &mut history, &diagnostics)
        .promote_validated_result(Promotion {
            config: &cfg,
            target,
            snapshot: &snapshot,
            old_nfu_lock: &NfuLock::empty(),
            old_overrides: &BTreeMap::new(),
            candidate_bytes: FLAKE_LOCK,
            candidate_lock: &candidate,
            eval: &eval,
            input_diffs: Vec::new(),
            action: RunAction::Retry,
            notes: Vec::new(),
        })
        .unwrap_err();
    assert!(matches!(err, TransactionError::History(_)));
    assert!(repo.writes.borrow().is_empty());
    assert_eq!(*repo.files.borrow(), before);
}

#[test]
fn commit_append_failure_after_lock_write_distinguishes_write_and_fsync() {
    let cfg = config();
    let target = cfg.select_target(None).unwrap();
    let candidate: FlakeLock = base_flake().parse().unwrap();
    let snapshot = "base".to_string();
    let eval = CandidateEvalResult {
        policy: cfg.fallback_policy(),
        packages: Vec::new(),
        verified_primary_packages: std::collections::BTreeSet::new(),
        selected_overrides: BTreeMap::new(),
        planned_local_builds: Vec::new(),
    };
    let diagnostics = MemoryDiagnostics::default();

    // 1. Only nfu.lock written + Write failure (clean rollback) -> names nfu.lock and advises `nfu retry`.
    let repo_nfu = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([(
            "/base/flake.lock".to_string(),
            base_flake(),
        )])),
        snapshot_intact: true,
        ..Default::default()
    };
    let mut history_write = MemoryHistory {
        commit_failure: Some(CommitFailureKind::WriteCleanRollback),
        ..Default::default()
    };
    let err_write = deps(
        &repo_nfu,
        &TestNix::default(),
        &mut history_write,
        &diagnostics,
    )
    .promote_validated_result(Promotion {
        config: &cfg,
        target,
        snapshot: &snapshot,
        old_nfu_lock: &NfuLock::empty(),
        old_overrides: &BTreeMap::new(),
        candidate_bytes: &base_flake(),
        candidate_lock: &candidate,
        eval: &eval,
        input_diffs: Vec::new(),
        action: RunAction::Retry,
        notes: Vec::new(),
    })
    .unwrap_err();
    let msg_write = err_write.to_string();
    assert!(msg_write.contains("nfu.lock"), "{msg_write}");
    assert!(!msg_write.contains("flake.lock"), "{msg_write}");
    assert!(msg_write.contains("failed to write history"), "{msg_write}");
    assert!(msg_write.contains("nfu retry"), "{msg_write}");

    // Follow-up retry records exactly 1 approval.
    let ok = deps(
        &repo_nfu,
        &TestNix::default(),
        &mut history_write,
        &diagnostics,
    )
    .promote_validated_result(Promotion {
        config: &cfg,
        target,
        snapshot: &snapshot,
        old_nfu_lock: &NfuLock::empty(),
        old_overrides: &BTreeMap::new(),
        candidate_bytes: &base_flake(),
        candidate_lock: &candidate,
        eval: &eval,
        input_diffs: Vec::new(),
        action: RunAction::Retry,
        notes: Vec::new(),
    })
    .unwrap();
    assert!(!ok.promoted);
    assert_eq!(history_write.records.len(), 1);

    // 2. Write + rollback failure -> reports both errors.
    let repo_dirty = workspace(true, false);
    let mut history_dirty = MemoryHistory {
        commit_failure: Some(CommitFailureKind::WriteDirtyRollback),
        ..Default::default()
    };
    let cand_new: FlakeLock = FLAKE_LOCK.parse().unwrap();
    let err_dirty = deps(
        &repo_dirty,
        &TestNix::default(),
        &mut history_dirty,
        &diagnostics,
    )
    .promote_validated_result(Promotion {
        config: &cfg,
        target,
        snapshot: &snapshot,
        old_nfu_lock: &NfuLock::empty(),
        old_overrides: &BTreeMap::new(),
        candidate_bytes: FLAKE_LOCK,
        candidate_lock: &cand_new,
        eval: &eval,
        input_diffs: Vec::new(),
        action: RunAction::Update,
        notes: Vec::new(),
    })
    .unwrap_err();
    let msg_dirty = err_dirty.to_string();
    assert!(msg_dirty.contains("flake.lock and nfu.lock"), "{msg_dirty}");
    assert!(msg_dirty.contains("disk full"), "{msg_dirty}");
    assert!(msg_dirty.contains("truncate failed"), "{msg_dirty}");

    // 3. Both locks written + fsync failure -> names both locks, identifies fsync, advises `nfu status`.
    let repo_sync = workspace(true, false);
    let mut history_sync = MemoryHistory {
        commit_failure: Some(CommitFailureKind::Sync),
        ..Default::default()
    };
    let err_sync = deps(
        &repo_sync,
        &TestNix::default(),
        &mut history_sync,
        &diagnostics,
    )
    .promote_validated_result(Promotion {
        config: &cfg,
        target,
        snapshot: &snapshot,
        old_nfu_lock: &NfuLock::empty(),
        old_overrides: &BTreeMap::new(),
        candidate_bytes: FLAKE_LOCK,
        candidate_lock: &cand_new,
        eval: &eval,
        input_diffs: Vec::new(),
        action: RunAction::Update,
        notes: Vec::new(),
    })
    .unwrap_err();
    let msg_sync = err_sync.to_string();
    assert!(msg_sync.contains("flake.lock and nfu.lock"), "{msg_sync}");
    assert!(msg_sync.contains("fsync failed"), "{msg_sync}");
    assert!(msg_sync.contains("durability is unconfirmed"), "{msg_sync}");
    assert!(msg_sync.contains("nfu status"), "{msg_sync}");
}

#[test]
fn plan_and_update_predict_identical_lock_changes() {
    use crate::lockfile::{OverrideEntry, OverrideReason};

    // 1. Absent nfu.lock + fallback.enable = false + unchanged flake.lock -> both true, plan keeps nfu.lock absent.
    let disabled_toml =
        CONFIG_TOML.replace("[fallback]\nenable = true", "[fallback]\nenable = false");
    let repo_absent = run_workspace("base1111", &base_flake());
    repo_absent.files.borrow_mut().remove("/base/nfu.lock");
    repo_absent
        .files
        .borrow_mut()
        .insert("/base/nfu.toml".to_string(), disabled_toml);
    let nix = MockNix {
        files: Some(&repo_absent.files),
        updated_flake_lock: Some(base_flake()),
        ..Default::default()
    };
    let mut history = seeded_history("lambda");
    let diagnostics = MemoryDiagnostics::default();
    let plan_report = deps(&repo_absent, &nix, &mut history, &diagnostics)
        .plan(&PlanOptions {
            target: None,
            inputs: vec!["nixpkgs".to_string()],
            verbose: false,
        })
        .unwrap();
    assert!(!plan_report.flake_lock_changed);
    assert!(plan_report.nfu_lock_changed);
    assert!(!repo_absent.files.borrow().contains_key("/base/nfu.lock"));

    let update_report = deps(&repo_absent, &nix, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: None,
            inputs: vec!["nixpkgs".to_string()],
            verbose: false,
        })
        .unwrap();
    assert_eq!(
        plan_report.flake_lock_changed,
        update_report.flake_lock_changed
    );
    assert_eq!(plan_report.nfu_lock_changed, update_report.nfu_lock_changed);
    assert!(repo_absent.files.borrow().contains_key("/base/nfu.lock"));

    // 2. Existing valid empty nfu.lock + unchanged flake.lock -> both false.
    let repo_present = run_workspace("base1111", &base_flake());
    let nix_present = MockNix {
        files: Some(&repo_present.files),
        updated_flake_lock: Some(base_flake()),
        ..Default::default()
    };
    let plan_same = deps(&repo_present, &nix_present, &mut history, &diagnostics)
        .plan(&PlanOptions {
            target: None,
            inputs: Vec::new(),
            verbose: false,
        })
        .unwrap();
    let upd_same = deps(&repo_present, &nix_present, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: None,
            inputs: Vec::new(),
            verbose: false,
        })
        .unwrap();
    assert!(!plan_same.flake_lock_changed);
    assert!(!plan_same.nfu_lock_changed);
    assert_eq!(plan_same.nfu_lock_changed, upd_same.nfu_lock_changed);

    // 3. Multi-target with legacy global override in nfu.lock and identical selected overrides -> both true.
    let multi_toml = format!(
        "{CONFIG_TOML}\n[targets.server]\ntype = \"nixos\"\nattr = \"nixosConfigurations.server\"\nchecks = false\n"
    );
    let legacy_global = NfuLock::new(
        1,
        BTreeMap::from([(
            "firefox".to_string(),
            OverrideEntry {
                source: OverrideSource::Input {
                    input: "nixpkgs-stable".to_string(),
                },
                reason: OverrideReason::CacheMiss,
                detail: String::new(),
                candidate_nixpkgs_rev: None,
            },
        )]),
        BTreeMap::new(),
    )
    .unwrap()
    .to_pretty_string()
    .unwrap();
    let repo_multi = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/nfu.toml".to_string(), multi_toml),
            ("/base/flake.lock".to_string(), base_flake()),
            ("/base/nfu.lock".to_string(), legacy_global.clone()),
        ])),
        snapshot_intact: true,
        head: "base1111".to_string(),
        ..Default::default()
    };
    let nix_multi = MockNix {
        files: Some(&repo_multi.files),
        updated_flake_lock: Some(base_flake()),
        dry_runs: queue([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
        ]),
        ..Default::default()
    };
    let plan_multi = deps(&repo_multi, &nix_multi, &mut history, &diagnostics)
        .plan(&PlanOptions {
            target: Some("lambda".to_string()),
            inputs: Vec::new(),
            verbose: false,
        })
        .unwrap();
    assert!(!plan_multi.flake_lock_changed);
    assert!(plan_multi.nfu_lock_changed);
    assert_eq!(repo_multi.files.borrow()["/base/nfu.lock"], legacy_global);

    let upd_multi = deps(&repo_multi, &nix_multi, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: Some("lambda".to_string()),
            inputs: Vec::new(),
            verbose: false,
        })
        .unwrap();
    assert_eq!(plan_multi.flake_lock_changed, upd_multi.flake_lock_changed);
    assert_eq!(plan_multi.nfu_lock_changed, upd_multi.nfu_lock_changed);
    let rewritten: NfuLock = repo_multi.files.borrow()["/base/nfu.lock"].parse().unwrap();
    assert!(rewritten.global_overrides().is_empty());
    assert!(
        rewritten
            .effective_overrides("lambda")
            .contains_key("firefox")
    );
}
