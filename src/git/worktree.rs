use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::{NamedTempFile, TempDir};

use super::GitError;
use crate::shared::fs_atomic::{self, FsError};
use crate::shared::process::run_command;
use crate::shared::signal;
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
        let submodules = super::gitlinks(repository_root)?;
        for change in changes {
            match change {
                TrackedFileChange::RemoveFromIndex(relative) => {
                    let destination = self.path.join(relative);
                    let parent = relative.parent().ok_or_else(|| {
                        GitError::Message("expected a relative tracked path".into())
                    })?;
                    fs_atomic::check_directory_path(&self.path, parent)?;
                    // A removed submodule leaves its empty directory behind.
                    let removed = if fs::symlink_metadata(&destination)
                        .is_ok_and(|metadata| metadata.is_dir())
                    {
                        fs::remove_dir(&destination)
                    } else {
                        fs::remove_file(&destination)
                    };
                    match removed {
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
                        &[
                            "--literal-pathspecs",
                            "rm",
                            "--cached",
                            "--ignore-unmatch",
                            "--",
                            relative_str,
                        ],
                    )?;
                }
                TrackedFileChange::MirrorFromWorktree(relative) => {
                    // Nix leaves submodules out of the source unless the flake
                    // asks for them, and nfu refuses such flakes.
                    if submodules.contains(relative) {
                        continue;
                    }
                    let source = repository_root.join(relative);
                    let destination = self.path.join(relative);
                    let parent = relative.parent().ok_or_else(|| {
                        GitError::Message("expected a relative tracked path".into())
                    })?;
                    fs_atomic::check_directory_path(repository_root, parent)?;
                    fs_atomic::check_directory_path(&self.path, parent)?;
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
                        let (mut input, metadata) = fs_atomic::open_regular_file(&source)?
                            .ok_or_else(|| {
                                FsError::new(
                                    "copy into worktree",
                                    &source,
                                    io::ErrorKind::NotFound.into(),
                                )
                            })?;
                        let mut output = fs::File::create(&staged)
                            .map_err(|e| FsError::new("create staged file", &staged, e))?;
                        io::copy(&mut input, &mut output)
                            .and_then(|_| output.set_permissions(metadata.permissions()))
                            .map_err(|e| FsError::new("copy into worktree", &source, e))?;
                    }
                    fs::rename(&staged, &destination)
                        .map_err(|e| FsError::new("replace worktree entry", &destination, e))?;
                    let relative_str = relative.to_str().ok_or_else(|| {
                        GitError::Message(format!("non-UTF-8 tracked path: {}", relative.display()))
                    })?;
                    // The checkout tracks it, even if `.gitignore` matches.
                    self.track(relative_str, true)?;
                }
            }
        }
        Ok(())
    }

    /// Adds a file of the temporary worktree to its index, so that Nix sees it.
    fn track(&self, relative_path: &str, force: bool) -> Result<(), GitError> {
        let output = super::run_git(
            &self.path,
            &[
                "--literal-pathspecs",
                "ls-files",
                "--error-unmatch",
                "--",
                relative_path,
            ],
        )?;
        if !output.status.success() {
            let mut args = vec!["--literal-pathspecs", "add"];
            if force {
                args.push("--force");
            }
            args.extend(["--", relative_path]);
            super::run_git_checked(&self.path, &args)?;
        }
        Ok(())
    }
}

impl WorktreeHandle for WorktreeGuard {
    fn path(&self) -> &Path {
        &self.path
    }

    fn ensure_tracked_in_worktree(&self, relative_path: &str) -> Result<(), GitError> {
        // Not forced: Nix would not see an ignored lock in the checkout either.
        self.track(relative_path, false)
    }

    fn check_file_path(&self, relative_path: &Path) -> Result<(), GitError> {
        fs_atomic::check_file_path(&self.path, relative_path)?;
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

    fn tracked_tree_fingerprint(&self, lock_file: &str) -> Result<String, GitError> {
        tracked_tree_fingerprint(&self.path, lock_file)
    }
}

/// Digest of the tracked files as they are in `root`, without the two locks.
/// Submodules are left out, as Nix leaves them out of the source.
pub(super) fn tracked_tree_fingerprint(root: &Path, lock_file: &str) -> Result<String, GitError> {
    let stage_args = ["ls-files", "-z", "--stage"];
    let stage_out = super::run_git(root, &stage_args)?;
    if !stage_out.status.success() {
        return Err(super::command_failed(&stage_args, &stage_out));
    }
    let diff_args = ["diff", "--name-only", "-z", "--"];
    let diff_out = super::run_git(root, &diff_args)?;
    if !diff_out.status.success() {
        return Err(super::command_failed(&diff_args, &diff_out));
    }
    let modified: HashSet<&[u8]> = diff_out
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .collect();

    let lock_bytes = lock_file.as_bytes();
    let mut entries: Vec<(&[u8], &[u8], &[u8])> = Vec::new();
    for record in stage_out
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else {
            return Err(GitError::Message(
                "unexpected git ls-files --stage output: missing tab".into(),
            ));
        };
        let meta = &record[..tab_pos];
        let path = &record[tab_pos + 1..];
        if path == b"flake.lock" || path == lock_bytes {
            continue;
        }
        let mut parts = meta.split(|&b| b == b' ');
        let (Some(mode), Some(sha)) = (parts.next(), parts.next()) else {
            return Err(GitError::Message(
                "unexpected git ls-files --stage metadata".into(),
            ));
        };
        if mode != b"160000" {
            entries.push((path, mode, sha));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let mut hasher = blake3::Hasher::new();
    let mut hash_entry = |path: &[u8], mode: &[u8], sha: &[u8]| {
        hasher.update(&(path.len() as u64).to_le_bytes());
        hasher.update(path);
        hasher.update(&(mode.len() as u64).to_le_bytes());
        hasher.update(mode);
        hasher.update(&(sha.len() as u64).to_le_bytes());
        hasher.update(sha);
    };

    for (path, mode, sha) in entries {
        if !modified.contains(path) {
            hash_entry(path, mode, sha);
            continue;
        }
        let rel_os = OsStr::from_bytes(path);
        let full_path = root.join(rel_os);
        let metadata = match fs::symlink_metadata(&full_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(FsError::new("inspect tracked file", full_path, err).into()),
        };
        if metadata.is_symlink() {
            let target = fs::read_link(&full_path)
                .map_err(|err| FsError::new("read symbolic link", &full_path, err))?;
            let mut temp = NamedTempFile::new()
                .map_err(|err| FsError::new("stage symlink target", &full_path, err))?;
            temp.write_all(target.as_os_str().as_bytes())
                .map_err(|err| FsError::new("write symlink target", temp.path(), err))?;
            temp.flush()
                .map_err(|err| FsError::new("flush symlink target", temp.path(), err))?;
            let computed = hash_git_object(root, temp.path().as_os_str(), true)?;
            hash_entry(path, b"120000", &computed);
        } else if metadata.is_file() {
            let effective_mode: &[u8] = if metadata.permissions().mode() & 0o111 != 0 {
                b"100755"
            } else {
                b"100644"
            };
            let computed = hash_git_object(root, rel_os, false)?;
            hash_entry(path, effective_mode, &computed);
        } else {
            hash_entry(path, mode, sha);
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn hash_git_object(cwd: &Path, path: &OsStr, no_filters: bool) -> Result<Vec<u8>, GitError> {
    signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
    let mut args: Vec<OsString> = Vec::with_capacity(4);
    args.push(OsString::from("hash-object"));
    if no_filters {
        args.push(OsString::from("--no-filters"));
    }
    args.push(OsString::from("--"));
    args.push(path.to_os_string());
    let output = run_command(cwd, "git", &args, false).map_err(super::map_process_error)?;
    if !output.status.success() {
        let path_display = path.to_string_lossy();
        let display = ["hash-object", path_display.as_ref()];
        return Err(super::command_failed(&display, &output));
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(trimmed.into_bytes())
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        remove(&self.repo_root, &self.path);
    }
}

/// Removes the worktrees that earlier runs left registered, for example after
/// `SIGKILL`. Only call while holding the run lock, when no run can own one.
pub(super) fn remove_abandoned(repo_root: &Path) {
    // Best effort: a failure here must not stop the run.
    let Ok(list) = super::run_git_checked(repo_root, &["worktree", "list", "--porcelain", "-z"])
    else {
        return;
    };
    // An empty field ends each worktree's record.
    for record in list.split("\0\0") {
        let mut fields = record.split('\0');
        let Some(path) = fields.find_map(|field| field.strip_prefix("worktree ")) else {
            continue;
        };
        // nfu only adds detached worktrees; one on a branch is the user's.
        if !fields.any(|field| field == "detached") {
            continue;
        }
        let worktree = Path::new(path);
        let Some(parent) = worktree.parent() else {
            continue;
        };
        let temporary = parent
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with("nfu-worktree-"));
        if !temporary || worktree.file_name() != Some(OsStr::new("wt")) {
            continue;
        }
        // Forced twice: a run killed during `worktree add` leaves a lock.
        let args = ["worktree", "remove", "--force", "--force", path];
        if super::run_git_checked(repo_root, &args).is_ok() {
            // Only if empty: nfu puts nothing else there.
            let _ = fs::remove_dir(parent);
        }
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
