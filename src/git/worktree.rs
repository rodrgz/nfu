use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::GitError;
use crate::shared::fs_atomic::FsError;
use crate::transaction::workspace::{TrackedFileChange, WorktreeHandle};

/// RAII guard for a detached temporary Git worktree.
///
/// Drop order invariant: `Drop::drop` runs before struct fields drop, so
/// `git worktree remove --force` executes while `_temp_dir` still exists and
/// `_temp_dir` cleans up any remaining parent directory afterward.
#[must_use = "dropping WorktreeGuard immediately removes the temporary worktree"]
pub(crate) struct WorktreeGuard {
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
        changes: &[TrackedFileChange],
    ) -> Result<(), GitError> {
        for change in changes {
            match change {
                TrackedFileChange::RemoveFromIndex(relative) => {
                    let destination = self.path.join(relative);
                    let parent = relative.parent().ok_or_else(|| {
                        GitError::Message("expected a relative tracked path".into())
                    })?;
                    crate::shared::fs_atomic::check_path(&self.path, parent)?;
                    match fs::remove_file(&destination) {
                        Ok(()) => (),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                        Err(e) => {
                            return Err(
                                FsError::new("remove index-deleted file", destination, e).into()
                            );
                        }
                    }
                    let relative_str = relative.to_str().ok_or_else(|| {
                        GitError::Message(format!("non-UTF-8 tracked path: {}", relative.display()))
                    })?;
                    super::run_git_checked(
                        &self.path,
                        &["rm", "--cached", "--ignore-unmatch", "--", relative_str],
                    )?;
                }
                TrackedFileChange::MirrorFromWorktree(relative) => {
                    let source = repository_root.join(relative);
                    let destination = self.path.join(relative);
                    let parent = relative.parent().ok_or_else(|| {
                        GitError::Message("expected a relative tracked path".into())
                    })?;
                    crate::shared::fs_atomic::check_path(repository_root, parent)?;
                    crate::shared::fs_atomic::check_path(&self.path, parent)?;
                    let metadata = match fs::symlink_metadata(&source) {
                        Ok(metadata) => metadata,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            match fs::remove_file(&destination) {
                                Ok(()) => (),
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                                Err(e) => {
                                    return Err(
                                        FsError::new("mirror deletion", destination, e).into()
                                    );
                                }
                            }
                            continue;
                        }
                        Err(e) => {
                            return Err(FsError::new("inspect tracked file", source, e).into());
                        }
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
                        .map_err(|e| FsError::new("create directory", &directory, e))?;
                    let staging = tempfile::tempdir_in(&directory)
                        .map_err(|e| FsError::new("stage tracked change", &directory, e))?;
                    let staged = staging.path().join("entry");
                    if metadata.is_symlink() {
                        fs::read_link(&source)
                            .and_then(|link| std::os::unix::fs::symlink(link, &staged))
                            .map_err(|e| FsError::new("copy symbolic link", &source, e))?;
                    } else {
                        fs::copy(&source, &staged)
                            .map_err(|e| FsError::new("copy into worktree", &source, e))?;
                    }
                    fs::rename(&staged, &destination)
                        .map_err(|e| FsError::new("replace worktree entry", &destination, e))?;
                    let relative_str = relative.to_str().ok_or_else(|| {
                        GitError::Message(format!("non-UTF-8 tracked path: {}", relative.display()))
                    })?;
                    self.ensure_tracked_in_worktree(relative_str)?;
                }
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

    fn check_safe_path(&self, relative_path: &Path) -> Result<(), GitError> {
        crate::shared::fs_atomic::check_path(&self.path, relative_path)?;
        Ok(())
    }

    fn source_fingerprint(&self, lock_file: &str) -> Result<String, GitError> {
        let ignore_override_lock = format!(":(exclude,literal){lock_file}");
        let args = [
            "diff",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "HEAD",
            "--",
            ".",
            ":(exclude,literal)flake.lock",
            &ignore_override_lock,
        ];
        let output = super::run_git(&self.path, &args)?;
        if !output.status.success() {
            return Err(super::command_failed(&args, &output));
        }
        Ok(blake3::hash(&output.stdout).to_hex().to_string())
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        remove(&self.repo_root, &self.path);
    }
}

pub(super) fn remove(repo_root: &Path, worktree_path: &Path) {
    // Cleanup has to run even when the interruption flag is set; failure here
    // is intentionally ignored because `Drop` cannot propagate errors and
    // `TempDir` removes the temporary directory afterward.
    let _ = Command::new("git")
        .current_dir(repo_root)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .output();
}
