use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use crate::history::{
    ApprovedBuildRecord, HistoryCommitError, HistoryError, HistoryLedgerPort, HistoryReadPort,
    LastKnownGood, LockPairIdentity, PreparedHistoryAppend,
};
use crate::lockfile::{FlakeLock, LockedSource, NfuLock, OverrideSource};
use crate::policy::{ManagedPackage, PackagesConfig, TargetConfig};
use crate::resolution::tests::{FLAKE_LOCK, TestNix, TestObserver, config};
use crate::resolution::{
    BuildOutput, BuildProbePort, DryRunPlan, EvalDiag, FlakeInspectorPort, NixFailure,
    NixFailureKind, NixToolchainPort, PackageDiscoveryPort, ReleaseArchivePort,
};
use crate::shared::fs_atomic::FsError;

use super::build::build_history_record;
use super::promote::write_lock_pair;
use super::workspace::{
    DiagnosticStorePort, GitError, GitWorkspacePort, TrackedFileChange, WorktreeHandle,
};
use super::{
    BuildOptions, InitOptions, Result, RollbackMode, RollbackOptions, RollbackOutcomeMode,
    RollbackReport, RunPhase, TransactionDeps, TransactionError, UpdateOptions,
    validate_update_inputs,
};

const TEST_DRV: &str = "/nix/store/11111111111111111111111111111111-firefox.drv";

const CONFIG_TOML: &str = r#"
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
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
    toml_writes: Cell<usize>,
    fail_nfu_write: bool,
    fail_flake_restore: bool,
    fail_flake_remove: bool,
    concurrent_flake_on_nfu_write: Option<String>,
    fail_toml_restore: bool,
    concurrent_toml_on_nfu_write: Option<String>,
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

    fn check_file_path(&self, _: &Path) -> std::result::Result<(), GitError> {
        Ok(())
    }

    fn source_fingerprint(&self, _: &str) -> GitResult<String> {
        Ok("source".to_owned())
    }

    fn tracked_tree_fingerprint(&self, _: &str) -> GitResult<String> {
        Ok("tree".to_owned())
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

    fn preview_path(&self) -> PathBuf {
        PathBuf::from("/git/nfu/preview.json")
    }

    fn update_cache_path(&self) -> PathBuf {
        PathBuf::from("/git/nfu/last-update.json")
    }

    fn read_file_bytes(&self, path: &Path) -> GitResult<Option<Vec<u8>>> {
        Ok(self
            .files
            .borrow()
            .get(path.to_str().unwrap())
            .map(|raw| raw.as_bytes().to_vec()))
    }

    fn file_exists(&self, path: &Path) -> bool {
        self.files.borrow().contains_key(path.to_str().unwrap())
    }

    fn check_file_path(&self, _: &Path) -> GitResult<()> {
        Ok(())
    }

    fn write_file_bytes(&self, path: &Path, value: &[u8]) -> GitResult<()> {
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
            if path.ends_with("nfu.lock")
                && let Some(external) = &self.concurrent_toml_on_nfu_write
            {
                self.files
                    .borrow_mut()
                    .insert("/base/nfu.toml".into(), external.clone());
            }
            if self.fail_nfu_write && path.ends_with("nfu.lock") {
                return Err(workspace_error("failed to write nfu.lock"));
            }
            if path.ends_with("nfu.toml") {
                let count = self.toml_writes.get();
                self.toml_writes.set(count + 1);
                if self.fail_toml_restore && count >= 1 {
                    return Err(workspace_error("failed to write original nfu.toml"));
                }
            }
            if path.ends_with("flake.lock") {
                let count = self.flake_writes.get();
                self.flake_writes.set(count + 1);
                if self.fail_flake_restore && count >= 1 {
                    return Err(workspace_error("failed to restore flake.lock"));
                }
            }
        }
        self.files
            .borrow_mut()
            .insert(name, std::str::from_utf8(value).unwrap().to_owned());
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

    fn has_commits(&self) -> GitResult<bool> {
        Ok(true)
    }

    fn has_submodules(&self) -> GitResult<bool> {
        Ok(false)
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

    fn verify_snapshot_contents(
        &self,
        _: &Self::Snapshot,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> GitResult<()> {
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

    fn rev_exists(&self, rev: &str) -> GitResult<bool> {
        Ok(rev.ends_with('^') && self.has_parent)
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

    fn has_validation(
        &self,
        target: &str,
        installable: &str,
        pair: &LockPairIdentity,
    ) -> std::result::Result<bool, HistoryError> {
        Ok(self.records.iter().any(|record| {
            record.target == target
                && record.installable.as_deref() == Some(installable)
                && record.lock_pair.as_ref() == Some(pair)
        }))
    }

    fn fingerprint(&self) -> std::result::Result<Option<String>, HistoryError> {
        if self.records.is_empty() {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(&self.records)?;
        Ok(Some(blake3::hash(&bytes).to_hex().to_string()))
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
    published_paths: RefCell<Vec<PathBuf>>,
    discovery_calls: Cell<usize>,
    check_calls: Cell<usize>,
    build_calls: Cell<usize>,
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

    fn flake_uses_submodules(&self, _: &Path) -> NixResult<bool> {
        Ok(false)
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

    fn check_locked_inputs(&self, _: &Path) -> NixResult<()> {
        Ok(())
    }

    fn settings_fingerprint(&self, _: &Path) -> NixResult<String> {
        Ok("nix settings".to_owned())
    }

    fn update_settings_fingerprint(&self, _: &Path) -> NixResult<String> {
        Ok("nix settings".to_owned())
    }
}

impl PackageDiscoveryPort for MockNix<'_> {
    fn discovery_fingerprint(&self) -> String {
        "test-discovery".into()
    }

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
    ) -> NixResult<crate::policy::DiscoveredPackages> {
        unreachable!()
    }

    fn resolve_explicit_packages(
        &self,
        _: &Path,
        _: &TargetConfig,
        config: &PackagesConfig,
        _: &BTreeMap<String, String>,
    ) -> NixResult<Vec<ManagedPackage>> {
        self.discovery_calls.set(self.discovery_calls.get() + 1);
        if config.include.is_empty() {
            return Ok(Vec::new());
        }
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
        if attr.ends_with(".passthru.nfuInput") {
            return Ok("nixpkgs-stable".into());
        }
        if attr.ends_with(".passthru.nfuNarHash") {
            return Ok("sha256-tarball=".into());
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

    fn realize_packages(
        &self,
        _: &Path,
        _: &[String],
        _: &Path,
        _: bool,
        _: bool,
    ) -> NixResult<()> {
        Ok(())
    }

    fn build_target(
        &self,
        _: &Path,
        _: &str,
        _: &Path,
        _: Option<&[String]>,
        _: bool,
    ) -> NixResult<Vec<BuildOutput>> {
        self.build_calls.set(self.build_calls.get() + 1);
        self.builds.borrow_mut().pop_front().unwrap_or(Ok(()))?;
        Ok(vec![BuildOutput {
            store_path: "/nix/store/fixture".to_owned(),
            link_suffix: Default::default(),
        }])
    }

    fn publish_output_links(
        &self,
        _: &Path,
        requested: &Path,
        _: &[BuildOutput],
    ) -> NixResult<Vec<String>> {
        self.published_paths
            .borrow_mut()
            .push(requested.to_path_buf());
        Ok(vec![requested.to_string_lossy().into_owned()])
    }

    fn flake_check(&self, _: &Path, _: bool) -> NixResult<()> {
        self.check_calls.set(self.check_calls.get() + 1);
        self.flake_checks.borrow_mut().pop_front().unwrap_or(Ok(()))
    }

    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String> {
        drvs.to_vec()
    }

    fn affected_package_drvs(&self, package_drvs: &[String], _: &[String]) -> HashSet<String> {
        package_drvs.iter().cloned().collect()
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
        installable: None,
        lock_pair: None,
        primary_locked: Some(base.root_input_locked("nixpkgs").unwrap()),
        packages: BTreeMap::new(),
    });
    history
}

fn run_rollback(repo: &MemoryWorkspace, mode: RollbackMode) -> Result<RollbackReport> {
    let mut history = MemoryHistory::default();
    let diagnostics = MemoryDiagnostics::default();
    deps(repo, &TestNix::default(), &mut history, &diagnostics).rollback(&RollbackOptions { mode })
}

fn update_with_candidate(repo: &MemoryWorkspace, candidate: &str) -> Result<super::RunReport> {
    let mut history = MemoryHistory::default();
    let diagnostics = MemoryDiagnostics::default();
    let nix = MockNix {
        files: Some(&repo.files),
        updated_flake_lock: Some(candidate.to_owned()),
        ..Default::default()
    };
    deps(repo, &nix, &mut history, &diagnostics).update(&UpdateOptions {
        target: None,
        inputs: Vec::new(),
        locked: false,
        dry_run: false,
        verbose: false,
    })
}

#[test]
fn missing_primary_aborts_before_writing_flake_lock() {
    let repo = run_workspace("base1111", &base_flake());
    let missing_primary = FLAKE_LOCK.replace("nixpkgs", "outro");
    let error = update_with_candidate(&repo, &missing_primary).unwrap_err();
    assert!(error.to_string().contains("nixpkgs"), "{error}");
    assert!(repo.writes.borrow().is_empty());
}

#[test]
fn update_restores_flake_lock_when_nfu_write_fails() {
    let mut repo = run_workspace("base1111", &base_flake());
    repo.fail_nfu_write = true;
    repo.files
        .borrow_mut()
        .insert("/base/nfu.lock".to_owned(), r#"{"version":1}"#.to_owned());
    let old_locks = (
        repo.files.borrow()["/base/flake.lock"].clone(),
        repo.files.borrow()["/base/nfu.lock"].clone(),
    );
    let error = update_with_candidate(&repo, FLAKE_LOCK).unwrap_err();
    assert!(error.to_string().contains("failed to write nfu.lock"));
    assert_eq!(repo.files.borrow()["/base/flake.lock"], old_locks.0);
    assert_eq!(repo.files.borrow()["/base/nfu.lock"], old_locks.1);
    assert_eq!(
        *repo.writes.borrow(),
        ["/base/flake.lock", "/base/nfu.lock", "/base/flake.lock"]
    );
}

#[test]
fn snapshot_change_aborts_update() {
    let mut repo = run_workspace("base1111", &base_flake());
    repo.snapshot_intact = false;
    let error = update_with_candidate(&repo, FLAKE_LOCK).unwrap_err();
    assert!(error.to_string().contains("snapshot changed"));
    assert!(repo.writes.borrow().is_empty());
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
    assert!(matches!(error, TransactionError::RestoreFile { .. }));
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
fn build_seeds_last_known_good_and_update_preserves_approval() {
    let repo = run_workspace("base1111", &base_flake());
    let mut history = MemoryHistory::default();
    let diagnostics = MemoryDiagnostics::default();
    let initial = MockNix::default();
    deps(&repo, &initial, &mut history, &diagnostics)
        .build(&BuildOptions {
            target: None,
            out_link: None,
            verbose: false,
        })
        .unwrap();

    let nix = MockNix {
        files: Some(&repo.files),
        updated_flake_lock: Some(FLAKE_LOCK.to_string()),
        dry_runs: queue([cache_miss(), cache_miss(), Ok(DryRunPlan::default())]),
        ..Default::default()
    };
    let report = deps(&repo, &nix, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: None,
            inputs: Vec::new(),
            locked: false,
            dry_run: false,
            verbose: false,
        })
        .unwrap();

    assert_eq!(report.phase, RunPhase::Prepared);
    assert_eq!(history.records.len(), 1);
    assert!(history.records[0].commit.is_none());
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
fn build_failure_leaves_working_tree_intact_and_saves_diagnostic() {
    let repo = run_workspace("head2222", FLAKE_LOCK);
    let nix = MockNix {
        flake_checks: queue([Err(nix_failure(NixFailureKind::EvalOrBuildFailure))]),
        ..Default::default()
    };
    let mut history = MemoryHistory::default();
    let diagnostics = MemoryDiagnostics::default();

    let error = deps(&repo, &nix, &mut history, &diagnostics)
        .build(&BuildOptions {
            target: None,
            out_link: None,
            verbose: false,
        })
        .unwrap_err();

    assert!(error.to_string().contains("nix flake check failed"));
    assert!(
        diagnostics
            .contents()
            .unwrap()
            .contains("nix flake check failed")
    );
    assert!(history.records.is_empty());
    assert!(repo.writes.borrow().is_empty());
}

#[test]
fn interrupted_preview_and_update_preserve_the_failure_log() {
    let diagnostics = MemoryDiagnostics::default();
    let sentinel = "previous failure log\n";
    diagnostics.write(sentinel).unwrap();

    let repo = run_workspace("base1111", &base_flake());
    let mut history = seeded_history("host");

    for dry_run in [true, false] {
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
                .update(&UpdateOptions {
                    target: None,
                    inputs: Vec::new(),
                    locked: false,
                    dry_run,
                    verbose: false,
                })
                .unwrap_err();
            assert!(matches!(err, TransactionError::Interrupted));
            assert_eq!(diagnostics.contents().as_deref(), Some(sentinel));
        }
    }
}

#[test]
fn interrupted_build_returns_interrupted_without_overwriting_failure_log() {
    let diagnostics = MemoryDiagnostics::default();
    let sentinel = "previous failure log\n";
    diagnostics.write(sentinel).unwrap();

    let repo = run_workspace("head2222", FLAKE_LOCK);
    let mut history = seeded_history("host");
    let opts = BuildOptions {
        target: None,
        out_link: None,
        verbose: false,
    };

    for nix in [
        MockNix {
            dry_runs: queue([Err(nix_failure(NixFailureKind::Interrupted))]),
            ..Default::default()
        },
        MockNix {
            flake_checks: queue([Err(nix_failure(NixFailureKind::Interrupted))]),
            ..Default::default()
        },
        MockNix {
            builds: queue([Err(nix_failure(NixFailureKind::Interrupted))]),
            ..Default::default()
        },
    ] {
        let err = deps(&repo, &nix, &mut history, &diagnostics)
            .build(&opts)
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
fn successful_build_clears_stale_diagnostic_log() {
    let diagnostics = MemoryDiagnostics::default();
    diagnostics.write("old failure\n").unwrap();
    assert!(diagnostics.existing_path().is_some());

    let repo = run_workspace("base1111", &base_flake());
    let mut history = MemoryHistory::default();
    deps(&repo, &MockNix::default(), &mut history, &diagnostics)
        .build(&BuildOptions {
            target: None,
            out_link: None,
            verbose: false,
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
    let config = config();
    let target = config.select_target(None).unwrap();
    let identity = LockPairIdentity::new(FLAKE_LOCK_WITH_SECONDARY, "{}");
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
        target,
        "nixpkgs",
        &flake_lock,
        &packages,
        &valid_overrides,
        identity.clone(),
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
        target,
        "nixpkgs",
        &flake_lock,
        &packages,
        &missing_overrides,
        identity,
    )
    .expect_err("unresolvable input override must error");
    assert!(err.to_string().contains("absent"), "{err}");
}

#[test]
fn init_recovers_config_when_the_lock_write_fails() {
    for (had_config, fail_restore, external) in [
        (true, false, None),
        (false, false, None),
        (true, true, None),
        (true, false, Some("external config")),
    ] {
        let mut repo = run_workspace("base1111", &base_flake());
        if !had_config {
            repo.files.borrow_mut().remove("/base/nfu.toml");
        }
        let mut original = repo.files.borrow().clone();
        let original_config = original.remove("/base/nfu.toml");
        repo.fail_nfu_write = true;
        repo.fail_toml_restore = fail_restore;
        repo.concurrent_toml_on_nfu_write = external.map(str::to_owned);
        let mut history = MemoryHistory::default();
        let error = deps(
            &repo,
            &TestNix::default(),
            &mut history,
            &MemoryDiagnostics::default(),
        )
        .init(&InitOptions {
            target: None,
            attr: Some("packages.x86_64-linux.default".into()),
            pkgs_attr: None,
            mode: None,
            validate_baseline: false,
            force: true,
        })
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("failed to write nfu.lock"), "{message}");
        let mut actual = repo.files.borrow().clone();
        let actual_config = actual.remove("/base/nfu.toml");
        if fail_restore {
            assert!(
                message.contains("failed to restore")
                    && message.contains("failed to write original nfu.toml"),
                "{message}"
            );
            assert!(
                actual_config
                    .unwrap()
                    .contains("packages.x86_64-linux.default")
            );
        } else if let Some(external) = external {
            assert!(
                message.contains("nfu.toml") && message.contains("concurrently"),
                "{message}"
            );
            assert_eq!(actual_config.as_deref(), Some(external));
        } else {
            assert_eq!(actual_config, original_config);
        }
        assert_eq!(actual, original);
        assert!(history.records.is_empty());
    }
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
        TransactionError::ConcurrentFileRecovery { .. }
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
    assert!(matches!(err, TransactionError::RestoreFile { .. }));
    let msg = err.to_string();
    assert!(msg.contains("failed to write nfu.lock"), "{msg}");
    assert!(msg.contains("failed to remove flake.lock"), "{msg}");
}

#[test]
fn prepare_append_failure_aborts_before_publishing_links() {
    let repo = run_workspace("base1111", &base_flake());
    let mut history = MemoryHistory {
        fail_prepare: true,
        ..Default::default()
    };
    let nix = MockNix::default();
    let diagnostics = MemoryDiagnostics::default();
    let err = deps(&repo, &nix, &mut history, &diagnostics)
        .build(&BuildOptions {
            target: None,
            out_link: Some(PathBuf::from("result")),
            verbose: false,
        })
        .unwrap_err();
    assert!(err.to_string().contains("read-only history"), "{err}");
    assert!(history.records.is_empty());
    assert!(repo.writes.borrow().is_empty());
    assert!(nix.published_paths.borrow().is_empty());
}

#[test]
fn build_approval_errors_identify_published_links() {
    for (failure, expected, excluded) in [
        (
            CommitFailureKind::WriteCleanRollback,
            &["failed to write history", "disk full", "nfu build"][..],
            "durability is unconfirmed",
        ),
        (
            CommitFailureKind::WriteDirtyRollback,
            &["failed to write history", "disk full", "truncate failed"][..],
            "durability is unconfirmed",
        ),
        (
            CommitFailureKind::Sync,
            &["fsync failed", "durability is unconfirmed", "nfu status"][..],
            "failed to write history",
        ),
    ] {
        let repo = run_workspace("base1111", &base_flake());
        let mut history = MemoryHistory {
            commit_failure: Some(failure),
            ..Default::default()
        };
        let nix = MockNix::default();
        let diagnostics = MemoryDiagnostics::default();
        let err = deps(&repo, &nix, &mut history, &diagnostics)
            .build(&BuildOptions {
                target: None,
                out_link: Some(PathBuf::from("result")),
                verbose: false,
            })
            .unwrap_err();
        let link = PathBuf::from("/base/result");
        assert_eq!(*nix.published_paths.borrow(), [link]);
        let message = err.to_string();
        assert!(
            message.contains("Output links were published at /base/result"),
            "{message}"
        );
        for part in expected {
            assert!(message.contains(part), "{message}");
        }
        assert!(!message.contains(excluded), "{message}");
        assert!(repo.writes.borrow().is_empty());
    }
}

#[test]
fn preview_and_update_predict_identical_lock_changes() {
    use crate::lockfile::{OverrideEntry, OverrideReason};
    use crate::resolution::tests::FLAKE_LOCK_WITH_SECONDARY;

    // 1. Absent nfu.lock + fallback.enable = false + unchanged flake.lock -> both true, the preview keeps nfu.lock absent.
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
    let mut history = seeded_history("host");
    let diagnostics = MemoryDiagnostics::default();
    let plan_report = deps(&repo_absent, &nix, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: None,
            inputs: vec!["nixpkgs".to_string()],
            locked: false,
            dry_run: true,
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
            locked: false,
            dry_run: false,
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
        .update(&UpdateOptions {
            target: None,
            inputs: Vec::new(),
            locked: false,
            dry_run: true,
            verbose: false,
        })
        .unwrap();
    let upd_same = deps(&repo_present, &nix_present, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: None,
            inputs: Vec::new(),
            locked: false,
            dry_run: false,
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
    let base_with_secondary = FLAKE_LOCK_WITH_SECONDARY.replace("candidate", "base");
    let repo_multi = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/nfu.toml".to_string(), multi_toml),
            ("/base/flake.lock".to_string(), base_with_secondary.clone()),
            ("/base/nfu.lock".to_string(), legacy_global.clone()),
        ])),
        snapshot_intact: true,
        head: "base1111".to_string(),
        ..Default::default()
    };
    let nix_multi = MockNix {
        files: Some(&repo_multi.files),
        updated_flake_lock: Some(base_with_secondary),
        dry_runs: queue([
            cache_miss(),
            cache_miss(),
            Ok(DryRunPlan::default()),
            Ok(DryRunPlan::default()),
        ]),
        ..Default::default()
    };
    let plan_multi = deps(&repo_multi, &nix_multi, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: Some("host".to_string()),
            inputs: Vec::new(),
            locked: false,
            dry_run: true,
            verbose: false,
        })
        .unwrap();
    assert!(!plan_multi.flake_lock_changed);
    assert!(plan_multi.nfu_lock_changed);
    assert_eq!(repo_multi.files.borrow()["/base/nfu.lock"], legacy_global);

    let upd_multi = deps(&repo_multi, &nix_multi, &mut history, &diagnostics)
        .update(&UpdateOptions {
            target: Some("host".to_string()),
            inputs: Vec::new(),
            locked: false,
            dry_run: false,
            verbose: false,
        })
        .unwrap();
    assert_eq!(plan_multi.flake_lock_changed, upd_multi.flake_lock_changed);
    assert_eq!(plan_multi.nfu_lock_changed, upd_multi.nfu_lock_changed);
    let rewritten: NfuLock = repo_multi.files.borrow()["/base/nfu.lock"].parse().unwrap();
    assert!(rewritten.global_overrides().is_empty());
    assert!(
        rewritten
            .effective_overrides("host")
            .contains_key("firefox")
    );
}

#[test]
fn build_rejects_missing_primary_before_discovery_checks_or_target_build() {
    for include in ["[]", "[\"firefox\"]"] {
        let toml = format!(
            r#"
version = 1
lock_file = "nfu.lock"
[inputs]
primary = "missing"
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
checks = true
[packages]
mode = "explicit"
include = {include}
"#
        );
        let repo = MemoryWorkspace {
            files: RefCell::new(BTreeMap::from([
                ("/base/nfu.toml".to_string(), toml),
                ("/base/flake.lock".to_string(), FLAKE_LOCK.to_string()),
                (
                    "/base/nfu.lock".to_string(),
                    NfuLock::empty().to_pretty_string().unwrap(),
                ),
            ])),
            snapshot_intact: true,
            ..Default::default()
        };
        let nix = MockNix::default();
        let mut history = MemoryHistory::default();
        let diagnostics = MemoryDiagnostics::default();
        let err = deps(&repo, &nix, &mut history, &diagnostics)
            .build(&BuildOptions {
                target: None,
                out_link: None,
                verbose: false,
            })
            .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
        assert_eq!(nix.discovery_calls.get(), 0);
        assert_eq!(nix.check_calls.get(), 0);
        assert_eq!(nix.build_calls.get(), 0);
        assert!(history.records.is_empty());
    }

    // Explicit flake-attr with include = [] still builds without inputs.primary.
    let flake_attr_toml = r#"
version = 1
lock_file = "nfu.lock"
[inputs]
primary = "missing"
[targets.default]
type = "flake-attr"
attr = "packages.x86_64-linux.default"
checks = false
[packages]
mode = "explicit"
include = []
"#;
    let repo_ok = MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            ("/base/nfu.toml".to_string(), flake_attr_toml.to_string()),
            ("/base/flake.lock".to_string(), FLAKE_LOCK.to_string()),
            (
                "/base/nfu.lock".to_string(),
                NfuLock::empty().to_pretty_string().unwrap(),
            ),
        ])),
        snapshot_intact: true,
        ..Default::default()
    };
    let nix_ok = MockNix::default();
    let mut history_ok = MemoryHistory::default();
    let diagnostics_ok = MemoryDiagnostics::default();
    let report = deps(&repo_ok, &nix_ok, &mut history_ok, &diagnostics_ok)
        .build(&BuildOptions {
            target: None,
            out_link: None,
            verbose: false,
        })
        .unwrap();
    assert_eq!(report.phase, RunPhase::Validated);
    assert_eq!(history_ok.records.len(), 1);
}
