use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::shared::fs_atomic::{self, FsError};
use crate::shared::process::{CommandOutput, ProcessError, run_command};
use crate::shared::run_lock::RunLock;
use crate::shared::signal;
use crate::transaction::workspace::{GitError, GitWorkspacePort, validated_ref_name};

mod diagnostics;
mod worktree;

pub use diagnostics::DiagnosticLog;
pub use worktree::WorktreeGuard;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseSnapshot {
    head_sha: String,
    flake_lock_hash: Option<blake3::Hash>,
    nfu_lock_hash: Option<blake3::Hash>,
}

impl BaseSnapshot {
    pub fn capture(repository: &GitCliAdapter, lock_file: &str) -> Result<Self, GitError> {
        Ok(Self {
            head_sha: repository.head_sha()?,
            flake_lock_hash: fs_atomic::file_hash(&repository.root().join("flake.lock"))
                .map_err(map_fs_error)?,
            nfu_lock_hash: fs_atomic::file_hash(&repository.root().join(lock_file))
                .map_err(map_fs_error)?,
        })
    }

    pub fn verify_intact(
        &self,
        repository: &GitCliAdapter,
        lock_file: &str,
    ) -> Result<(), GitError> {
        repository.ensure_index_clean()?;
        let current = Self::capture(repository, lock_file)?;
        if current.head_sha != self.head_sha {
            return Err(GitError::Message(format!(
                "base repository HEAD changed concurrently ({} -> {}); aborting promotion to avoid overwriting changes",
                &self.head_sha[..self.head_sha.len().min(8)],
                &current.head_sha[..current.head_sha.len().min(8)]
            )));
        }
        if current.flake_lock_hash != self.flake_lock_hash {
            return Err(GitError::Message(
                "flake.lock changed concurrently while validating; aborting promotion".to_owned(),
            ));
        }
        if current.nfu_lock_hash != self.nfu_lock_hash {
            return Err(GitError::Message(format!(
                "{lock_file} changed concurrently while validating; aborting promotion"
            )));
        }
        Ok(())
    }

    pub fn head(&self) -> &str {
        &self.head_sha
    }
}

/// Git CLI adapter for a repository containing a flake.
#[derive(Debug, Clone)]
pub struct GitCliAdapter {
    root: PathBuf,
    git_common_dir: PathBuf,
}

impl GitCliAdapter {
    pub fn discover() -> Result<Self, GitError> {
        if let Ok(current) = env::current_dir()
            && let Ok(repository) = Self::from_dir(&current)
        {
            return Ok(repository);
        }
        if let Ok(flake) = env::var("FLAKE") {
            let path = PathBuf::from(flake);
            if let Ok(repository) = Self::from_dir(&path) {
                return Ok(repository);
            }
        }
        Err(GitError::Message(
            "run nfu inside a Git flake repository (or set FLAKE)".to_owned(),
        ))
    }

    pub fn from_dir(directory: &Path) -> Result<Self, GitError> {
        let top = run_git_checked(directory, &["rev-parse", "--show-toplevel"])?;
        let root = PathBuf::from(top.trim());
        if !root.join("flake.nix").exists() {
            return Err(GitError::Message(format!(
                "flake.nix not found in '{}'",
                root.display()
            )));
        }
        let common_raw = run_git_checked(&root, &["rev-parse", "--git-common-dir"])?;
        let common_path = PathBuf::from(common_raw.trim());
        let git_common_dir = if common_path.is_absolute() {
            common_path
        } else {
            root.join(common_path)
        };
        Ok(Self {
            root,
            git_common_dir,
        })
    }

    pub fn git_common_dir(&self) -> &Path {
        &self.git_common_dir
    }

    pub fn run_git(&self, args: &[&str]) -> Result<CommandOutput, GitError> {
        run_git(&self.root, args)
    }

    pub fn run_git_checked(&self, args: &[&str]) -> Result<String, GitError> {
        run_git_checked(&self.root, args)
    }

    fn resolve_path(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }
}

impl GitWorkspacePort for GitCliAdapter {
    type Worktree = WorktreeGuard;
    type Snapshot = BaseSnapshot;
    type RunLock = RunLock;

    fn root(&self) -> &Path {
        &self.root
    }

    fn head_sha(&self) -> Result<String, GitError> {
        Ok(self
            .run_git_checked(&["rev-parse", "HEAD"])?
            .trim()
            .to_owned())
    }

    fn has_commits(&self) -> bool {
        self.run_git(&["rev-parse", "--verify", "HEAD"])
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    fn ensure_index_clean(&self) -> Result<(), GitError> {
        let output = self.run_git(&["diff", "--cached", "--quiet", "--"])?;
        if !output.status.success() {
            return Err(GitError::Message(
                "staged Git changes exist; commit or unstage them before running nfu".to_owned(),
            ));
        }
        Ok(())
    }

    fn is_tracked(&self, relative_path: &str) -> bool {
        self.run_git(&["ls-files", "--error-unmatch", "--", relative_path])
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    fn is_file_dirty(&self, relative_path: &str) -> Result<bool, GitError> {
        if !self.is_tracked(relative_path) {
            return Ok(false);
        }
        let output = self.run_git(&["diff", "--quiet", "--", relative_path])?;
        Ok(!output.status.success())
    }

    fn dirty_tracked_files(&self) -> Result<Vec<PathBuf>, GitError> {
        use std::os::unix::ffi::OsStrExt;
        let args = ["diff", "HEAD", "--no-renames", "--name-only", "-z", "--"];
        let output = self.run_git(&args)?;
        if !output.status.success() {
            return Err(command_failed(&args, &output));
        }
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| PathBuf::from(std::ffi::OsStr::from_bytes(name)))
            .collect())
    }

    fn read_ref(&self, reference: &str) -> Option<String> {
        if !self
            .run_git(&["check-ref-format", reference])
            .ok()?
            .status
            .success()
        {
            return None;
        }
        self.run_git(&["show-ref", "--verify", "--hash", reference])
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|sha| !sha.is_empty())
    }

    fn update_validated_ref(&self, target: &str, commit_sha: &str) -> Result<(), GitError> {
        let reference = validated_ref_name(target);
        self.run_git_checked(&["check-ref-format", &reference])?;
        self.run_git_checked(&["update-ref", &reference, commit_sha])?;
        Ok(())
    }

    fn show_file_at(
        &self,
        revision: &str,
        relative_path: &str,
    ) -> Result<Option<String>, GitError> {
        let specification = format!("{revision}:{relative_path}");
        let output = self.run_git(&["show", &specification])?;
        if output.status.success() {
            Ok(Some(output.stdout_lossy()))
        } else {
            Ok(None)
        }
    }

    fn commit_subject(&self, revision: &str) -> Result<String, GitError> {
        Ok(self
            .run_git_checked(&["log", "-1", "--format=%s", revision])?
            .trim()
            .to_owned())
    }

    fn commit_changed_files(&self, revision: &str) -> Result<Vec<String>, GitError> {
        let output = self.run_git_checked(&[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-z",
            "-r",
            revision,
        ])?;
        Ok(output.split_terminator('\0').map(str::to_owned).collect())
    }

    fn rev_exists(&self, revision: &str) -> bool {
        self.run_git(&["rev-parse", "--verify", revision])
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    fn recent_commits_with_distinct_lock(&self, limit: usize) -> Result<Vec<String>, GitError> {
        let output = self.run_git_checked(&["rev-list", "--max-count=30", "HEAD"])?;
        let mut results = Vec::new();
        let mut last_hash: Option<blake3::Hash> = None;
        for revision in output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            if let Some(lock_content) = self.show_file_at(revision, "flake.lock")? {
                let hash = blake3::hash(lock_content.as_bytes());
                if last_hash != Some(hash) {
                    results.push(revision.to_owned());
                    last_hash = Some(hash);
                    if results.len() >= limit {
                        break;
                    }
                }
            }
        }
        Ok(results)
    }

    fn stage_and_commit(&self, paths: &[&str], message: &str) -> Result<String, GitError> {
        let mut add_args = vec!["add", "--"];
        add_args.extend_from_slice(paths);
        self.run_git_checked(&add_args)?;

        let mut diff_args = vec!["diff", "--cached", "--quiet", "--"];
        diff_args.extend_from_slice(paths);
        let diff_output = self.run_git(&diff_args)?;
        if diff_output.status.success() {
            return Err(GitError::Message("no staged changes to commit".to_owned()));
        }

        self.run_git_checked(&["commit", "-m", message])?;
        self.head_sha()
    }

    fn create_worktree(&self, commit_ref: &str) -> Result<WorktreeGuard, GitError> {
        signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
        let temporary = tempfile::Builder::new()
            .prefix("nfu-worktree-")
            .tempdir()
            .map_err(|error| {
                map_fs_error(FsError::new("create temporary worktree directory", ".", error))
            })?;
        let worktree_path = temporary.path().join("wt");
        let path_string = worktree_path.to_string_lossy().to_string();
        let result =
            self.run_git_checked(&["worktree", "add", "--detach", &path_string, commit_ref]);
        if let Err(error) = result {
            worktree::remove(&self.root, &worktree_path);
            return Err(error);
        }
        Ok(WorktreeGuard::new(
            self.root.clone(),
            worktree_path,
            temporary,
        ))
    }

    fn acquire_run_lock(&self) -> Result<RunLock, GitError> {
        RunLock::acquire(&self.git_common_dir).map_err(|err| GitError::RunLock(err.to_string()))
    }

    fn capture_snapshot(&self, lock_file: &str) -> Result<BaseSnapshot, GitError> {
        BaseSnapshot::capture(self, lock_file)
    }

    fn verify_snapshot(&self, snapshot: &BaseSnapshot, lock_file: &str) -> Result<(), GitError> {
        snapshot.verify_intact(self, lock_file)
    }

    fn snapshot_head<'a>(&self, snapshot: &'a BaseSnapshot) -> &'a str {
        snapshot.head()
    }

    fn read_file(&self, path: &Path) -> Result<Option<String>, GitError> {
        let resolved = self.resolve_path(path);
        match fs::read_to_string(&resolved) {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(map_fs_error(FsError::new("read", resolved, error))),
        }
    }

    fn write_file(&self, path: &Path, content: &str) -> Result<(), GitError> {
        let resolved = self.resolve_path(path);
        fs_atomic::atomic_write_file(&resolved, content).map_err(map_fs_error)
    }

    fn file_exists(&self, path: &Path) -> bool {
        self.resolve_path(path).is_file()
    }

    fn check_safe_path(&self, relative_path: &Path) -> Result<(), GitError> {
        fs_atomic::check_path(&self.root, relative_path).map_err(map_fs_error)
    }

    fn overlay_local_tracked_changes(
        &self,
        worktree: &WorktreeGuard,
        dirty_files: &[PathBuf],
    ) -> Result<(), GitError> {
        worktree.overlay_local_tracked_changes(&self.root, dirty_files)
    }
}

pub fn run_git(cwd: &Path, args: &[&str]) -> Result<CommandOutput, GitError> {
    signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
    run_command(cwd, "git", args, false).map_err(map_process_error)
}

pub fn run_git_checked(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    let output = run_git(cwd, args)?;
    if !output.status.success() {
        return Err(command_failed(args, &output));
    }
    Ok(output.stdout_lossy())
}

fn command_failed(args: &[&str], output: &CommandOutput) -> GitError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let details = if stdout.is_empty() {
        stderr
    } else if stderr.is_empty() {
        stdout
    } else {
        format!("{stderr}\n{stdout}")
    };
    GitError::CommandFailed {
        args: args.join(" "),
        status: output.status.code(),
        details,
    }
}

pub(super) fn map_fs_error(error: FsError) -> GitError {
    GitError::Filesystem(error.to_string())
}

fn map_process_error(error: ProcessError) -> GitError {
    if matches!(error, ProcessError::Interrupted { .. }) {
        GitError::Interrupted
    } else {
        GitError::Process(error.to_string())
    }
}
