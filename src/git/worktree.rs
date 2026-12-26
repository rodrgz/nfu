use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::{GitError, map_fs_error};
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
        dirty_files: &[PathBuf],
    ) -> Result<(), GitError> {
        for relative in dirty_files {
            let source = repository_root.join(relative);
            let destination = self.path.join(relative);
            let parent = relative
                .parent()
                .ok_or_else(|| GitError::Message("expected a relative tracked path".into()))?;
            crate::shared::fs_atomic::check_path(repository_root, parent).map_err(map_fs_error)?;
            crate::shared::fs_atomic::check_path(&self.path, parent).map_err(map_fs_error)?;
            let metadata = match fs::symlink_metadata(&source) {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match fs::remove_file(&destination) {
                        Ok(()) => (),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                        Err(e) => {
                            return Err(map_fs_error(FsError::new("mirror deletion", destination, e)));
                        }
                    }
                    continue;
                }
                Err(e) => return Err(map_fs_error(FsError::new("inspect tracked file", source, e))),
            };
            if !metadata.is_file() && !metadata.is_symlink() {
                return Err(GitError::Message(format!(
                    "unsupported tracked entry: {}",
                    relative.display()
                )));
            }
            // Rename over the entry itself, even when HEAD recorded a symlink.
            let directory = self.path.join(parent);
            fs::create_dir_all(&directory)
                .map_err(|e| map_fs_error(FsError::new("create directory", &directory, e)))?;
            let staging = tempfile::tempdir_in(&directory)
                .map_err(|e| map_fs_error(FsError::new("stage tracked change", &directory, e)))?;
            let staged = staging.path().join("entry");
            if metadata.is_symlink() {
                fs::read_link(&source)
                    .and_then(|link| std::os::unix::fs::symlink(link, &staged))
                    .map_err(|e| map_fs_error(FsError::new("copy symbolic link", &source, e)))?;
            } else {
                fs::copy(&source, &staged)
                    .map_err(|e| map_fs_error(FsError::new("copy into worktree", &source, e)))?;
            }
            fs::rename(&staged, &destination)
                .map_err(|e| map_fs_error(FsError::new("replace worktree entry", &destination, e)))?;
            let relative_str = relative.to_str().ok_or_else(|| {
                GitError::Message(format!("non-UTF-8 tracked path: {}", relative.display()))
            })?;
            self.ensure_tracked_in_worktree(relative_str)?;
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

    fn check_safe_path(&self, relative_path: &Path) -> Result<(), GitError> {
        crate::shared::fs_atomic::check_path(&self.path, relative_path).map_err(map_fs_error)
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
