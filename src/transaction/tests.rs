use std::cell::{Cell, RefCell};

use crate::resolution::tests::{FLAKE_LOCK, TestHistory, TestNix, TestObserver, config};

use super::promote::Promotion;
use super::workspace::GitError;
use super::*;

#[derive(Default)]
struct MemoryWorkspace {
    files: RefCell<BTreeMap<String, String>>,
    writes: RefCell<Vec<String>>,
    fail_nfu_write: bool,
    snapshot_intact: bool,
    commits: Cell<usize>,
    validated: Cell<bool>,
}

struct UnusedWorktree;

impl WorktreeHandle for UnusedWorktree {
    fn path(&self) -> &Path {
        unreachable!()
    }

    fn ensure_tracked_in_worktree(&self, _: &str) -> std::result::Result<(), GitError> {
        unreachable!()
    }
}

type GitResult<T> = std::result::Result<T, GitError>;

fn workspace_error(message: &str) -> GitError {
    GitError::Message(message.to_string())
}

impl GitWorkspacePort for MemoryWorkspace {
    type Worktree = UnusedWorktree;
    type Snapshot = ();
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

    fn write_file(&self, path: &Path, value: &str) -> GitResult<()> {
        let name = path.to_str().unwrap().to_string();
        self.writes.borrow_mut().push(name.clone());
        if self.fail_nfu_write && path.ends_with("nfu.lock") {
            return Err(workspace_error("failed to write nfu.lock"));
        }
        self.files.borrow_mut().insert(name, value.to_string());
        Ok(())
    }

    fn acquire_run_lock(&self) -> GitResult<Self::RunLock> {
        unreachable!()
    }
    fn head_sha(&self) -> GitResult<String> {
        unreachable!()
    }
    fn has_commits(&self) -> bool {
        unreachable!()
    }
    fn ensure_index_clean(&self) -> GitResult<()> {
        unreachable!()
    }
    fn dirty_tracked_files(&self) -> GitResult<Vec<String>> {
        unreachable!()
    }
    fn get_validated_commit(&self, _: &str) -> Option<String> {
        None
    }
    fn is_file_dirty(&self, _: &str) -> GitResult<bool> {
        Ok(false)
    }
    fn is_tracked(&self, _: &str) -> bool {
        true
    }

    fn capture_snapshot(&self, _: &str) -> GitResult<Self::Snapshot> {
        Ok(())
    }

    fn snapshot_head<'a>(&self, _: &'a Self::Snapshot) -> &'a str {
        "base"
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

    fn update_validated_ref(&self, _: &str, _: &str) -> GitResult<()> {
        self.validated.set(true);
        Ok(())
    }

    fn create_worktree(&self, _: &str) -> GitResult<Self::Worktree> {
        unreachable!()
    }
    fn overlay_local_tracked_changes(&self, _: &Self::Worktree, _: &[String]) -> GitResult<()> {
        unreachable!()
    }
    fn show_file_at(&self, _: &str, _: &str) -> GitResult<Option<String>> {
        unreachable!()
    }
    fn commit_subject(&self, _: &str) -> GitResult<String> {
        unreachable!()
    }
    fn commit_changed_files(&self, _: &str) -> GitResult<Vec<String>> {
        unreachable!()
    }
    fn rev_exists(&self, _: &str) -> bool {
        unreachable!()
    }
    fn recent_commits_with_distinct_lock(&self, _: usize) -> GitResult<Vec<String>> {
        unreachable!()
    }
}

fn workspace(snapshot_intact: bool, fail_nfu_write: bool) -> MemoryWorkspace {
    MemoryWorkspace {
        files: RefCell::new(BTreeMap::from([
            (
                "/base/flake.lock".to_string(),
                FLAKE_LOCK.replace("candidate", "base"),
            ),
            ("/base/nfu.lock".to_string(), "{}".to_string()),
        ])),
        snapshot_intact,
        fail_nfu_write,
        ..Default::default()
    }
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
    let mut deps = TransactionDeps {
        repo,
        nix: &TestNix::default(),
        history,
        observer: &TestObserver,
        diagnostics: &DiagnosticLog::new(Path::new("/git")),
    };
    let eval = CandidateEvalResult {
        policy: config.fallback_policy(),
        packages: Vec::new(),
        selected_overrides: BTreeMap::new(),
        planned_local_builds: Vec::new(),
    };
    deps.promote_validated_result(Promotion {
        config: &config,
        target,
        snapshot: &(),
        old_nfu_lock: &NfuLock::empty(),
        old_overrides: &BTreeMap::new(),
        candidate_bytes,
        candidate_lock: &candidate,
        eval: &eval,
        input_diffs: Vec::new(),
        no_commit: false,
        has_unrelated_dirty: false,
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
