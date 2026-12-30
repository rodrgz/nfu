use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::GitError;
use crate::shared::fs_atomic::{self, FsError};
use crate::shared::signal;
use crate::transaction::workspace::WorktreeHandle;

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

    /// Fills the empty worktree with the tracked files of the checkout, as they
    /// are on disk. `HEAD` stays, so that Nix sees the same commit.
    pub(crate) fn copy_tracked_files(&self, repository_root: &Path) -> Result<(), GitError> {
        for (path, submodule) in super::tracked_files(repository_root)? {
            signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
            let destination = self.path.join(&path);
            // Nix leaves submodules out of the source unless the flake asks for
            // them, and nfu refuses such flakes.
            let copied = if submodule {
                fs::create_dir_all(&destination)
            } else {
                copy_entry(repository_root, &path, &destination)
            };
            copied.map_err(|error| FsError::new("copy into worktree", &path, error))?;
        }
        super::run_git_checked(&self.path, &["read-tree", "HEAD"])?;
        // The checkout tracks these files, even if `.gitignore` matches.
        let add = [
            "-c",
            "core.safecrlf=false",
            "add",
            "--all",
            "--force",
            "--",
            ".",
        ];
        super::run_git_checked(&self.path, &add).map(drop)
    }

    /// Adds a file of the temporary worktree to its index, so that Nix sees it.
    fn track(&self, relative_path: &str) -> Result<(), GitError> {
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
            super::run_git_checked(
                &self.path,
                &["--literal-pathspecs", "add", "--", relative_path],
            )?;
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
        self.track(relative_path)
    }

    fn check_file_path(&self, relative_path: &Path) -> Result<(), GitError> {
        fs_atomic::check_file_path(&self.path, relative_path)?;
        Ok(())
    }

    fn tracked_tree_fingerprint(&self, lock_file: &str) -> Result<String, GitError> {
        tracked_tree_fingerprint(&self.path, lock_file)
    }
}

/// What the checkout has at a tracked path.
enum Entry {
    /// A symbolic link and its target.
    Link(PathBuf),
    File {
        executable: bool,
    },
}

/// `None` means deleted, as it does for Git: nothing is there, a directory
/// took the file's place, or something above it is no longer a directory.
fn tracked_entry(root: &Path, path: &Path) -> io::Result<Option<Entry>> {
    let mut here = root.to_path_buf();
    let mut found: Option<fs::Metadata> = None;
    for name in path {
        // From the top down, so that a link on the way is not followed.
        if found.as_ref().is_some_and(|above| !above.is_dir()) {
            return Ok(None);
        }
        here.push(name);
        found = match fs::symlink_metadata(&here) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            metadata => Some(metadata?),
        };
    }
    let Some(metadata) = found.filter(|metadata| !metadata.is_dir()) else {
        return Ok(None);
    };
    if metadata.is_symlink() {
        Ok(Some(Entry::Link(fs::read_link(&here)?)))
    } else if metadata.is_file() {
        // The bit that Git and Nix look at.
        let executable = metadata.permissions().mode() & 0o100 != 0;
        Ok(Some(Entry::File { executable }))
    } else {
        Err(io::Error::other("neither a file nor a symbolic link"))
    }
}

/// Copies what the checkout has at `path`, if anything.
fn copy_entry(root: &Path, path: &Path, destination: &Path) -> io::Result<()> {
    let Some(entry) = tracked_entry(root, path)? else {
        return Ok(());
    };
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    match entry {
        Entry::Link(target) => std::os::unix::fs::symlink(target, destination),
        // Takes the permissions along.
        Entry::File { .. } => fs::copy(root.join(path), destination).map(drop),
    }
}

/// Digest of the tracked files as they are on disk in `root`, without the two
/// locks and without submodules, which Nix leaves out of the source.
pub(super) fn tracked_tree_fingerprint(root: &Path, lock_file: &str) -> Result<String, GitError> {
    let left_out = [Path::new("flake.lock"), Path::new(lock_file)];
    let mut hasher = blake3::Hasher::new();
    for (path, submodule) in super::tracked_files(root)? {
        signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
        if submodule || left_out.contains(&path.as_path()) {
            continue;
        }
        let entry = tracked_entry(root, &path)
            .map_err(|error| FsError::new("inspect tracked file", &path, error))?;
        let (kind, content) = match entry {
            None => continue,
            Some(Entry::Link(target)) => (b'l', blake3::hash(target.as_os_str().as_bytes())),
            Some(Entry::File { executable }) => {
                let Some(content) = fs_atomic::file_hash(&root.join(&path))? else {
                    continue;
                };
                (if executable { b'x' } else { b'f' }, content)
            }
        };
        hasher.update(path.as_os_str().as_bytes());
        hasher.update(&[0, kind]);
        hasher.update(content.as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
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
