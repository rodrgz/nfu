use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::GitError;
use crate::shared::fs_atomic::FsError;
use crate::transaction::workspace::WorktreeHandle;

pub struct WorktreeGuard {
    repo_root: PathBuf,
    path: PathBuf,
    _temp_dir: TempDir,
}

impl WorktreeGuard {
    pub(crate) fn new(repo_root: PathBuf, path: PathBuf, temp_dir: TempDir) -> Self {
        Self {
            repo_root,
            path,
            _temp_dir: temp_dir,
        }
    }

    pub(crate) fn overlay_local_tracked_changes(
        &self,
        repository_root: &Path,
        dirty_files: &[String],
    ) -> Result<(), GitError> {
        for relative in dirty_files {
            let source = repository_root.join(relative);
            let destination = self.path.join(relative);
            if source.exists() {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        GitError::Filesystem(FsError::new("create directory", parent, error))
                    })?;
                }
                fs::copy(&source, &destination).map_err(|error| {
                    GitError::Filesystem(FsError::new("copy into worktree", &source, error))
                })?;
            } else if destination.exists() {
                fs::remove_file(&destination).map_err(|error| {
                    GitError::Filesystem(FsError::new(
                        "mirror deletion in worktree",
                        &destination,
                        error,
                    ))
                })?;
            }
        }
        Ok(())
    }
}

impl WorktreeHandle for WorktreeGuard {
    fn path(&self) -> &Path {
        &self.path
    }

    fn ensure_tracked_in_worktree(&self, relative_path: &str) -> Result<(), GitError> {
        let output = super::run_git(
            &self.path,
            &["ls-files", "--error-unmatch", "--", relative_path],
        )?;
        if !output.status.success() {
            super::run_git_checked(&self.path, &["add", "--", relative_path])?;
        }
        Ok(())
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        remove(&self.repo_root, &self.path);
    }
}

pub(super) fn remove(repo_root: &Path, worktree_path: &Path) {
    // Cleanup has to run even when the interruption flag is set.
    let _ = Command::new("git")
        .current_dir(repo_root)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .output();
}
