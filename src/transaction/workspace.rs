use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::shared::{fs_atomic::FsError, process::ProcessError, run_lock::RunLockError};

#[derive(Debug, Error)]
pub(crate) enum GitError {
    #[error("failed to {action} '{path}': {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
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
    pub(crate) fn is_interrupted(&self) -> bool {
        matches!(self, Self::Interrupted)
    }

    pub(crate) fn io(action: &'static str, path: impl AsRef<Path>, source: std::io::Error) -> Self {
        Self::Io {
            action,
            path: path.as_ref().to_path_buf(),
            source,
        }
    }
}

type Result<T> = std::result::Result<T, GitError>;

pub(crate) trait WorktreeHandle {
    fn path(&self) -> &Path;
    fn ensure_tracked_in_worktree(&self, path: &str) -> Result<()>;
}

pub(crate) trait GitWorkspacePort {
    type Worktree: WorktreeHandle;
    type Snapshot;
    type RunLock;

    fn root(&self) -> &Path;
    fn read_file(&self, path: &Path) -> Result<Option<String>>;
    fn write_file(&self, path: &Path, content: &str) -> Result<()>;
    fn file_exists(&self, path: &Path) -> bool;
    fn acquire_run_lock(&self) -> Result<Self::RunLock>;
    fn head_sha(&self) -> Result<String>;
    fn has_commits(&self) -> bool;
    fn ensure_index_clean(&self) -> Result<()>;
    fn is_tracked(&self, path: &str) -> bool;
    fn is_file_dirty(&self, path: &str) -> Result<bool>;
    fn dirty_tracked_files(&self) -> Result<Vec<String>>;
    fn capture_snapshot(&self, lock_file: &str) -> Result<Self::Snapshot>;
    fn snapshot_head<'a>(&self, snapshot: &'a Self::Snapshot) -> &'a str;
    fn verify_snapshot(&self, snapshot: &Self::Snapshot, lock_file: &str) -> Result<()>;
    fn get_validated_commit(&self, target: &str) -> Option<String>;
    fn update_validated_ref(&self, target: &str, commit: &str) -> Result<()>;
    fn stage_and_commit(&self, paths: &[&str], message: &str) -> Result<String>;
    fn create_worktree(&self, commit: &str) -> Result<Self::Worktree>;
    fn overlay_local_tracked_changes(
        &self,
        worktree: &Self::Worktree,
        paths: &[String],
    ) -> Result<()>;
    fn show_file_at(&self, commit: &str, path: &str) -> Result<Option<String>>;
    fn commit_subject(&self, commit: &str) -> Result<String>;
    fn commit_changed_files(&self, commit: &str) -> Result<Vec<String>>;
    fn rev_exists(&self, rev: &str) -> bool;
    fn recent_commits_with_distinct_lock(&self, limit: usize) -> Result<Vec<String>>;
}

pub(crate) fn validated_ref_name(target: &str) -> String {
    let sanitized: String = target
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '@') {
                character
            } else {
                '_'
            }
        })
        .collect();
    format!("refs/nfu/validated/{sanitized}")
}
