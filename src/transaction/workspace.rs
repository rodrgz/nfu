use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::shared::failure::FailureKind;
use crate::shared::fs_atomic::FsError;
use crate::shared::process::ProcessError;
use crate::shared::run_lock::RunLockError;

#[derive(Debug, Error)]
pub(crate) enum GitError {
    #[error("git command interrupted by signal")]
    Interrupted,
    #[error("failed to start git: {0}")]
    Process(#[from] ProcessError),
    #[error("git {args} failed (exit {status:?}): {details}")]
    CommandFailed {
        args: String,
        status: Option<i32>,
        details: String,
    },
    #[error("filesystem error: {0}")]
    Filesystem(#[from] FsError),
    #[error("run-lock error: {0}")]
    RunLock(#[from] RunLockError),
    #[error("{0}")]
    Message(String),
}

impl GitError {
    pub(crate) fn kind(&self) -> FailureKind {
        match self {
            Self::Interrupted => FailureKind::Interrupted,
            Self::Process(error) => error.kind(),
            // Without a status, a signal killed git.
            Self::CommandFailed { status: None, .. } => FailureKind::Machine,
            Self::CommandFailed {
                status: Some(_), ..
            }
            | Self::Message(_) => FailureKind::Failure,
            Self::Filesystem(error) => error.kind(),
            Self::RunLock(error) => error.kind(),
        }
    }

    pub(crate) const fn is_interrupted(&self) -> bool {
        matches!(self, Self::Interrupted)
    }
}

type Result<T> = std::result::Result<T, GitError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrackedFileChange {
    MirrorFromWorktree(PathBuf),
    RemoveFromIndex(PathBuf),
}

pub(crate) trait DiagnosticStorePort {
    fn existing_path(&self) -> Option<PathBuf>;
    fn write(&self, content: &str) -> std::result::Result<PathBuf, FsError>;
    fn clear(&self);
}

pub(super) fn check_repo_lock_paths(repo: &impl GitWorkspacePort, lock_file: &str) -> Result<()> {
    for file in ["flake.lock", lock_file] {
        repo.check_file_path(Path::new(file))?;
    }
    Ok(())
}

pub(super) fn check_worktree_file_paths(
    worktree: &impl WorktreeHandle,
    lock_file: &str,
) -> Result<()> {
    for file in ["nfu.toml", "flake.lock", lock_file] {
        worktree.check_file_path(Path::new(file))?;
    }
    Ok(())
}

pub(crate) trait WorktreeHandle {
    fn path(&self) -> &Path;
    fn ensure_tracked_in_worktree(&self, path: &str) -> Result<()>;
    fn check_file_path(&self, relative_path: &Path) -> Result<()>;
    fn source_fingerprint(&self, lock_file: &str) -> Result<String>;
    fn tracked_tree_fingerprint(&self, lock_file: &str) -> Result<String>;
}

pub(crate) trait GitWorkspacePort {
    type Worktree: WorktreeHandle;
    type Snapshot;
    type RunLock;

    fn root(&self) -> &Path;
    fn preview_path(&self) -> PathBuf;
    fn update_cache_path(&self) -> PathBuf;
    fn read_file_bytes(&self, path: &Path) -> Result<Option<Vec<u8>>>;
    fn write_file_bytes(&self, path: &Path, content: &[u8]) -> Result<()>;
    fn read_file(&self, path: &Path) -> Result<Option<String>> {
        self.read_file_bytes(path)?
            .map(String::from_utf8)
            .transpose()
            .map_err(|error| {
                FsError::new(
                    "read",
                    path,
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error),
                )
                .into()
            })
    }
    fn write_file(&self, path: &Path, content: &str) -> Result<()> {
        self.write_file_bytes(path, content.as_bytes())
    }
    fn remove_file(&self, path: &Path) -> Result<()>;
    fn file_exists(&self, path: &Path) -> bool;
    fn check_file_path(&self, relative_path: &Path) -> Result<()>;
    fn acquire_run_lock(&self) -> Result<Self::RunLock>;
    fn head_sha(&self) -> Result<String>;
    fn has_commits(&self) -> Result<bool>;
    fn has_submodules(&self) -> Result<bool>;
    fn is_file_dirty(&self, path: &str) -> Result<bool>;
    fn dirty_tracked_files(&self) -> Result<Vec<TrackedFileChange>>;
    /// The checkout's counterpart of `WorktreeHandle::tracked_tree_fingerprint`:
    /// both give the same digest for the same tracked files.
    fn tracked_tree_fingerprint(&self, lock_file: &str) -> Result<String>;
    fn capture_snapshot(&self, lock_file: &str) -> Result<Self::Snapshot>;
    fn snapshot_head<'a>(&self, snapshot: &'a Self::Snapshot) -> &'a str;
    fn verify_snapshot_contents(
        &self,
        snapshot: &Self::Snapshot,
        lock_file: &str,
        flake: Option<&str>,
        nfu: Option<&str>,
    ) -> Result<()>;
    fn verify_snapshot(&self, snapshot: &Self::Snapshot, lock_file: &str) -> Result<()>;
    fn create_worktree(&self, commit: &str) -> Result<Self::Worktree>;
    fn overlay_local_tracked_changes(
        &self,
        worktree: &Self::Worktree,
        changes: &[TrackedFileChange],
    ) -> Result<()>;
    fn show_file_at(&self, commit: &str, path: &str) -> Result<Option<String>>;
    /// The commits that changed any of `paths`, newest first.
    fn commits_touching(&self, paths: &[&str]) -> Result<Vec<String>>;
    fn rev_exists(&self, rev: &str) -> Result<bool>;
}
