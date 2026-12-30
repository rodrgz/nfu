use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::shared::failure::FailureKind;
use crate::shared::fs_atomic::{self, FsError};
use crate::shared::process::{CommandOutput, ProcessError, run_command};
use crate::shared::run_lock::RunLock;
use crate::shared::signal;
use crate::transaction::workspace::{GitError, GitWorkspacePort, TrackedFileChange};

mod diagnostics;
mod worktree;

pub(crate) use diagnostics::DiagnosticLog;
pub(crate) use worktree::WorktreeGuard;

fn truncate_sha(sha: &str) -> &str {
    if sha.len() <= 8 {
        return sha;
    }
    let mut end = 8;
    while end > 0 && !sha.is_char_boundary(end) {
        end -= 1;
    }
    sha.get(..end).unwrap_or(sha)
}

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseSnapshot {
    head_sha: String,
    flake_lock_hash: Option<blake3::Hash>,
    nfu_lock_hash: Option<blake3::Hash>,
}

impl BaseSnapshot {
    pub(crate) fn capture(repository: &GitCliAdapter, lock_file: &str) -> Result<Self, GitError> {
        repository.check_file_path(Path::new("flake.lock"))?;
        repository.check_file_path(Path::new(lock_file))?;
        Ok(Self {
            head_sha: repository.head_sha()?,
            flake_lock_hash: fs_atomic::file_hash(&repository.root().join("flake.lock"))?,
            nfu_lock_hash: fs_atomic::file_hash(&repository.root().join(lock_file))?,
        })
    }

    pub(crate) fn verify_intact(
        &self,
        repository: &GitCliAdapter,
        lock_file: &str,
    ) -> Result<(), GitError> {
        let current = Self::capture(repository, lock_file)?;
        if current.head_sha != self.head_sha {
            return Err(GitError::Message(format!(
                "base repository HEAD changed concurrently ({} -> {}); aborting transaction",
                truncate_sha(&self.head_sha),
                truncate_sha(&current.head_sha)
            )));
        }
        self.verify_hashes(lock_file, current.flake_lock_hash, current.nfu_lock_hash)
    }

    fn verify_hashes(
        &self,
        lock_file: &str,
        flake: Option<blake3::Hash>,
        nfu: Option<blake3::Hash>,
    ) -> Result<(), GitError> {
        if flake != self.flake_lock_hash {
            return Err(GitError::Message(
                "flake.lock changed concurrently; aborting transaction".to_owned(),
            ));
        }
        if nfu != self.nfu_lock_hash {
            return Err(GitError::Message(format!(
                "{lock_file} changed concurrently; aborting transaction"
            )));
        }
        Ok(())
    }

    pub(crate) fn head(&self) -> &str {
        &self.head_sha
    }
}

/// Git CLI adapter for a repository containing a flake.
#[derive(Debug, Clone)]
pub(crate) struct GitCliAdapter {
    root: PathBuf,
    git_dir: PathBuf,
    git_common_dir: PathBuf,
}

impl GitCliAdapter {
    /// The repository of the current directory, or else the one `FLAKE` names.
    pub(crate) fn discover() -> Result<Self, GitError> {
        const HINT: &str = "run nfu inside a Git flake repository (or set FLAKE)";
        let current = env::current_dir()
            .map_err(|source| GitError::Message(format!("{HINT}: {source}")))
            .and_then(|current| Self::from_dir(&current));
        let error = match current {
            Ok(repository) => return Ok(repository),
            // `git` is missing, was killed or was interrupted, which another
            // directory would not change.
            Err(error) if error.kind() != FailureKind::Failure => return Err(error),
            Err(error) => error,
        };
        if let Some(flake) = env::var_os("FLAKE").filter(|flake| !flake.is_empty()) {
            return Self::from_flake_variable(Path::new(&flake));
        }
        Err(match error {
            // For a repository owned by someone else, Git's advice stands as it
            // is. Its other messages may be translated, so they are not matched.
            GitError::CommandFailed { details, .. } if !details.contains("safe.directory") => {
                GitError::Message(format!("{HINT}: {details}"))
            }
            error => error,
        })
    }

    fn from_flake_variable(path: &Path) -> Result<Self, GitError> {
        let invalid = |reason: &str| {
            GitError::Message(format!("invalid FLAKE '{}': {reason}", path.display()))
        };
        // Starting `git` in a missing directory fails like a missing `git`.
        if !path.is_dir() {
            return Err(invalid("not an accessible directory"));
        }
        Self::from_dir(path).map_err(|error| {
            if error.kind() == FailureKind::Failure {
                invalid(&error.to_string())
            } else {
                error
            }
        })
    }

    pub(crate) fn from_dir(directory: &Path) -> Result<Self, GitError> {
        let top = run_git_checked(directory, &["rev-parse", "--show-toplevel"])?;
        let root = PathBuf::from(top.trim());
        if !root.join("flake.nix").exists() {
            return Err(GitError::Message(format!(
                "flake.nix not found in '{}'",
                root.display()
            )));
        }
        let git_dir = run_git_checked(&root, &["rev-parse", "--absolute-git-dir"])?;
        let common = run_git_checked(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        Ok(Self {
            root,
            git_dir: PathBuf::from(git_dir.trim()),
            git_common_dir: PathBuf::from(common.trim()),
        })
    }

    pub(crate) fn git_common_dir(&self) -> &Path {
        &self.git_common_dir
    }

    pub(crate) fn run_git(&self, args: &[&str]) -> Result<CommandOutput, GitError> {
        run_git(&self.root, args)
    }

    pub(crate) fn run_git_checked(&self, args: &[&str]) -> Result<String, GitError> {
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

    fn preview_path(&self) -> PathBuf {
        self.git_dir.join("nfu/preview.json")
    }

    fn update_cache_path(&self) -> PathBuf {
        self.git_dir.join("nfu/last-update.json")
    }

    fn head_sha(&self) -> Result<String, GitError> {
        match self.run_git_checked(&["rev-parse", "HEAD"]) {
            Ok(sha) => Ok(sha.trim().to_owned()),
            Err(_) if matches!(self.has_commits(), Ok(false)) => Err(GitError::Message(
                "the repository has no commits yet; commit the flake first".to_owned(),
            )),
            Err(error) => Err(error),
        }
    }

    fn has_commits(&self) -> Result<bool, GitError> {
        let args = ["rev-parse", "--verify", "--quiet", "HEAD"];
        let output = self.run_git(&args)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(command_failed(&args, &output)),
        }
    }

    fn is_file_dirty(&self, relative_path: &str) -> Result<bool, GitError> {
        if !self.has_commits()? {
            return Ok(false);
        }
        let cached_args: &[&str] = &[
            "--literal-pathspecs",
            "diff",
            "--cached",
            "--quiet",
            "--",
            relative_path,
        ];
        let worktree_args: &[&str] = &[
            "--literal-pathspecs",
            "diff",
            "--quiet",
            "--",
            relative_path,
        ];
        let mut dirty = false;
        for args in [cached_args, worktree_args] {
            let output = self.run_git(args)?;
            match output.status.code() {
                Some(0) => {}
                Some(1) => dirty = true,
                _ => return Err(command_failed(args, &output)),
            }
        }
        Ok(dirty)
    }

    fn dirty_tracked_files(&self) -> Result<Vec<TrackedFileChange>, GitError> {
        let cached_args = [
            "diff",
            "--cached",
            "--no-renames",
            "--name-status",
            "-z",
            "--",
        ];
        let cached_output = self.run_git(&cached_args)?;
        if !cached_output.status.success() {
            return Err(command_failed(&cached_args, &cached_output));
        }
        let worktree_args = ["diff", "--no-renames", "--name-status", "-z", "--"];
        let worktree_output = self.run_git(&worktree_args)?;
        if !worktree_output.status.success() {
            return Err(command_failed(&worktree_args, &worktree_output));
        }

        let mut changes = BTreeMap::new();
        for (status, path) in parse_name_status_z(&cached_output.stdout)? {
            let change = if status.as_slice() == b"D" {
                TrackedFileChange::RemoveFromIndex(path.clone())
            } else {
                TrackedFileChange::MirrorFromWorktree(path.clone())
            };
            changes.insert(path, change);
        }
        for (_, path) in parse_name_status_z(&worktree_output.stdout)? {
            changes.insert(path.clone(), TrackedFileChange::MirrorFromWorktree(path));
        }

        let mut removals = Vec::new();
        let mut mirrors = Vec::new();
        for change in changes.into_values() {
            match change {
                TrackedFileChange::RemoveFromIndex(_) => removals.push(change),
                TrackedFileChange::MirrorFromWorktree(_) => mirrors.push(change),
            }
        }
        removals.extend(mirrors);
        Ok(removals)
    }

    fn show_file_at(
        &self,
        revision: &str,
        relative_path: &str,
    ) -> Result<Option<String>, GitError> {
        let ls_args = [
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            revision,
            "--",
            relative_path,
        ];
        let ls_output = self.run_git(&ls_args)?;
        if !ls_output.status.success() {
            return Err(command_failed(&ls_args, &ls_output));
        }
        if ls_output.stdout.is_empty() {
            return Ok(None);
        }
        let specification = format!("{revision}:{relative_path}");
        self.run_git_checked(&["show", &specification]).map(Some)
    }

    fn commits_touching(&self, paths: &[&str]) -> Result<Vec<String>, GitError> {
        let mut args = Vec::with_capacity(4 + paths.len());
        args.extend(["--literal-pathspecs", "log", "--format=%H", "--"]);
        args.extend_from_slice(paths);
        let output = self.run_git_checked(&args)?;
        Ok(output.lines().map(str::to_owned).collect())
    }

    fn rev_exists(&self, revision: &str) -> Result<bool, GitError> {
        let args = ["rev-parse", "--verify", "--quiet", revision];
        let output = self.run_git(&args)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(command_failed(&args, &output)),
        }
    }

    fn create_worktree(&self, commit_ref: &str) -> Result<WorktreeGuard, GitError> {
        signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
        let temporary = tempfile::Builder::new()
            .prefix("nfu-worktree-")
            .tempdir()
            .map_err(|error| FsError::new("create temporary worktree directory", ".", error))?;
        let worktree_path = temporary.path().join("wt");
        let path_string = worktree_path.to_string_lossy();
        // The user's hooks are for their checkout, not for this throwaway copy.
        let result = self.run_git_checked(&[
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "--detach",
            &path_string,
            commit_ref,
        ]);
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
        let lock = RunLock::acquire(&self.git_common_dir)?;
        // Every run that owns a worktree holds this lock.
        worktree::remove_abandoned(&self.root);
        Ok(lock)
    }

    fn has_submodules(&self) -> Result<bool, GitError> {
        Ok(!gitlinks(&self.root)?.is_empty())
    }

    fn tracked_tree_fingerprint(&self, lock_file: &str) -> Result<String, GitError> {
        worktree::tracked_tree_fingerprint(&self.root, lock_file)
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

    fn verify_snapshot_contents(
        &self,
        snapshot: &BaseSnapshot,
        lock_file: &str,
        flake: Option<&str>,
        nfu: Option<&str>,
    ) -> Result<(), GitError> {
        snapshot.verify_hashes(
            lock_file,
            flake.map(|raw| blake3::hash(raw.as_bytes())),
            nfu.map(|raw| blake3::hash(raw.as_bytes())),
        )
    }

    fn read_file_bytes(&self, path: &Path) -> Result<Option<Vec<u8>>, GitError> {
        fs_atomic::read_regular_file(&self.resolve_path(path)).map_err(GitError::from)
    }

    fn write_file_bytes(&self, path: &Path, content: &[u8]) -> Result<(), GitError> {
        fs_atomic::atomic_write_regular_file(&self.resolve_path(path), content)
            .map_err(GitError::from)
    }

    fn remove_file(&self, path: &Path) -> Result<(), GitError> {
        let resolved = self.resolve_path(path);
        match fs::remove_file(&resolved) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(FsError::new("remove", resolved, error).into()),
        }
    }

    fn file_exists(&self, path: &Path) -> bool {
        fs::symlink_metadata(self.resolve_path(path)).is_ok_and(|metadata| metadata.is_file())
    }

    fn check_file_path(&self, relative_path: &Path) -> Result<(), GitError> {
        fs_atomic::check_file_path(&self.root, relative_path)?;
        Ok(())
    }

    fn overlay_local_tracked_changes(
        &self,
        worktree: &WorktreeGuard,
        changes: &[TrackedFileChange],
    ) -> Result<(), GitError> {
        worktree.overlay_local_tracked_changes(&self.root, changes)
    }
}

fn parse_name_status_z(stdout: &[u8]) -> Result<Vec<(Vec<u8>, PathBuf)>, GitError> {
    use std::os::unix::ffi::OsStrExt;

    let mut entries = Vec::new();
    let mut parts = stdout.split(|byte| *byte == 0);
    while let Some(status) = parts.next() {
        if status.is_empty() {
            continue;
        }
        let Some(path) = parts.next() else {
            return Err(GitError::Message(
                "unexpected git diff --name-status -z output: missing path".into(),
            ));
        };
        if path.is_empty() {
            return Err(GitError::Message(
                "unexpected git diff --name-status -z output: empty path".into(),
            ));
        }
        entries.push((
            status.to_vec(),
            PathBuf::from(std::ffi::OsStr::from_bytes(path)),
        ));
    }
    Ok(entries)
}

/// Paths that the index records as submodules.
fn gitlinks(repository: &Path) -> Result<HashSet<PathBuf>, GitError> {
    use std::os::unix::ffi::OsStrExt;

    let args = ["ls-files", "-z", "--stage"];
    let output = run_git(repository, &args)?;
    if !output.status.success() {
        return Err(command_failed(&args, &output));
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|record| record.starts_with(b"160000 "))
        .filter_map(|record| record.split(|byte| *byte == b'\t').nth(1))
        .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
        .collect())
}

pub(crate) fn run_git(cwd: &Path, args: &[&str]) -> Result<CommandOutput, GitError> {
    signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
    run_command(cwd, "git", args, false).map_err(map_process_error)
}

pub(crate) fn run_git_checked(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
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
        status: output.status,
        details,
    }
}

fn map_process_error(error: ProcessError) -> GitError {
    if matches!(error, ProcessError::Interrupted { .. }) {
        GitError::Interrupted
    } else {
        GitError::Process(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transaction::workspace::WorktreeHandle;
    use std::os::unix::fs::PermissionsExt;

    fn init_git_repo() -> (tempfile::TempDir, GitCliAdapter) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.name", "Test User"],
            vec!["config", "user.email", "test@example.com"],
        ] {
            run_git_checked(root, &args).expect("git setup");
        }
        fs::write(root.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        fs::write(root.join("local.nix"), "\"from-head\"\n").unwrap();
        fs::write(root.join("old.nix"), "\"old\"\n").unwrap();
        fs::write(root.join("tracked.nix"), "\"base\"\n").unwrap();
        run_git_checked(root, &["add", "."]).unwrap();
        run_git_checked(root, &["commit", "-m", "init"]).unwrap();
        let adapter = GitCliAdapter::from_dir(root).expect("git adapter");
        (dir, adapter)
    }

    #[test]
    fn dirty_tracked_files_classifies_index_removals_and_worktree_edits() {
        let (dir, adapter) = init_git_repo();
        let root = dir.path();

        // git rm --cached keeps file on disk (`D ` / `??`).
        run_git_checked(root, &["rm", "--cached", "local.nix"]).unwrap();
        assert!(root.join("local.nix").exists());

        // AM: staged new file then modified on disk.
        fs::write(root.join("added.nix"), "\"staged\"\n").unwrap();
        run_git_checked(root, &["add", "added.nix"]).unwrap();
        fs::write(root.join("added.nix"), "\"edited\"\n").unwrap();

        // AD: staged new file then deleted from disk.
        fs::write(root.join("deleted.nix"), "\"temp\"\n").unwrap();
        run_git_checked(root, &["add", "deleted.nix"]).unwrap();
        fs::remove_file(root.join("deleted.nix")).unwrap();

        // git mv old.nix new.nix.
        run_git_checked(root, &["mv", "old.nix", "new.nix"]).unwrap();

        // Unstaged modification on tracked file (` M`).
        fs::write(root.join("tracked.nix"), "\"unstaged\"\n").unwrap();

        let changes = adapter.dirty_tracked_files().expect("dirty changes");
        assert_eq!(
            changes,
            vec![
                TrackedFileChange::RemoveFromIndex(PathBuf::from("local.nix")),
                TrackedFileChange::RemoveFromIndex(PathBuf::from("old.nix")),
                TrackedFileChange::MirrorFromWorktree(PathBuf::from("added.nix")),
                TrackedFileChange::MirrorFromWorktree(PathBuf::from("deleted.nix")),
                TrackedFileChange::MirrorFromWorktree(PathBuf::from("new.nix")),
                TrackedFileChange::MirrorFromWorktree(PathBuf::from("tracked.nix")),
            ]
        );
    }

    #[test]
    fn dirty_tracked_files_returns_command_failed_on_git_error() {
        let (dir, adapter) = init_git_repo();
        // Corrupt the Git index so `git diff --cached` fails with exit 128.
        fs::write(dir.path().join(".git/index"), b"not-a-git-index").unwrap();
        let err = adapter
            .dirty_tracked_files()
            .expect_err("corrupt index must fail");
        assert!(
            matches!(
                err,
                GitError::CommandFailed { status, .. } if status.code() == Some(128)
            ),
            "expected GitError::CommandFailed(128), got: {err:?}"
        );
    }

    #[test]
    fn a_git_error_names_the_exit_status_or_the_signal() {
        use std::os::unix::process::ExitStatusExt;

        for (raw, shown, kind) in [
            (128 << 8, "(exit status: 128)", FailureKind::Failure),
            (9, "(signal: 9 (SIGKILL))", FailureKind::Machine),
        ] {
            let error = command_failed(
                &["status"],
                &CommandOutput {
                    status: std::process::ExitStatus::from_raw(raw),
                    stdout: Vec::new(),
                    stderr: b"fatal: broken".to_vec(),
                },
            );
            assert_eq!(
                error.to_string(),
                format!("git status failed {shown}: fatal: broken")
            );
            assert_eq!(error.kind(), kind);
        }
    }

    #[test]
    fn is_file_dirty_detects_mm_and_propagates_git_errors() {
        let (dir, adapter) = init_git_repo();
        let root = dir.path();

        // Clean file -> false.
        assert!(!adapter.is_file_dirty("tracked.nix").unwrap());

        // Staged modification -> true.
        fs::write(root.join("tracked.nix"), "\"rev3\"\n").unwrap();
        run_git_checked(root, &["add", "tracked.nix"]).unwrap();
        assert!(adapter.is_file_dirty("tracked.nix").unwrap());

        // MM state: HEAD = "\"base\"\n", index = "\"rev3\"\n", disk = "\"base\"\n".
        fs::write(root.join("tracked.nix"), "\"base\"\n").unwrap();
        assert!(
            adapter.is_file_dirty("tracked.nix").unwrap(),
            "MM state must be reported dirty"
        );
        // Index must remain untouched at rev3.
        assert_eq!(
            run_git_checked(root, &["show", ":tracked.nix"]).unwrap(),
            "\"rev3\"\n"
        );

        // Corrupt index -> GitError::CommandFailed(128).
        fs::write(root.join(".git/index"), b"corrupt").unwrap();
        let err = adapter
            .is_file_dirty("tracked.nix")
            .expect_err("corrupt index must fail");
        assert!(matches!(
            err,
            GitError::CommandFailed { status, .. } if status.code() == Some(128)
        ));
    }

    #[test]
    fn tracked_tree_fingerprint_survives_lock_commits_and_detects_source_edits() {
        let (dir, adapter) = init_git_repo();
        let root = dir.path();
        fs::write(root.join("flake.lock"), "{\"v\":1}\n").unwrap();
        fs::write(root.join("nfu.lock"), "{\"overrides\":{},\"version\":1}\n").unwrap();
        std::os::unix::fs::symlink("tracked.nix", root.join("link.nix")).unwrap();
        run_git_checked(root, &["add", "flake.lock", "nfu.lock", "link.nix"]).unwrap();
        run_git_checked(root, &["commit", "-m", "add locks"]).unwrap();

        let head1 = adapter.head_sha().unwrap();
        let fp_clean = {
            let wt = adapter.create_worktree(&head1).unwrap();
            let changes = adapter.dirty_tracked_files().unwrap();
            adapter
                .overlay_local_tracked_changes(&wt, &changes)
                .unwrap();
            wt.tracked_tree_fingerprint("nfu.lock").unwrap()
        };

        // Modifying and committing lockfiles must not alter tracked_tree_fingerprint.
        fs::write(root.join("flake.lock"), "{\"v\":2}\n").unwrap();
        fs::write(
            root.join("nfu.lock"),
            "{\"overrides\":{\"a\":{}},\"version\":1}\n",
        )
        .unwrap();
        let fp_dirty_locks = {
            let wt = adapter.create_worktree(&head1).unwrap();
            let changes = adapter.dirty_tracked_files().unwrap();
            adapter
                .overlay_local_tracked_changes(&wt, &changes)
                .unwrap();
            wt.tracked_tree_fingerprint("nfu.lock").unwrap()
        };
        assert_eq!(fp_dirty_locks, fp_clean);

        run_git_checked(root, &["add", "flake.lock", "nfu.lock"]).unwrap();
        run_git_checked(root, &["commit", "-m", "commit locks"]).unwrap();
        let head2 = adapter.head_sha().unwrap();
        let fp_committed_locks = {
            let wt = adapter.create_worktree(&head2).unwrap();
            wt.tracked_tree_fingerprint("nfu.lock").unwrap()
        };
        assert_eq!(fp_committed_locks, fp_clean);

        // Editing a tracked file changes the fingerprint, and committing that edit keeps the new fingerprint.
        fs::write(root.join("tracked.nix"), "\"edited\"\n").unwrap();
        let fp_dirty_src = {
            let wt = adapter.create_worktree(&head2).unwrap();
            let changes = adapter.dirty_tracked_files().unwrap();
            adapter
                .overlay_local_tracked_changes(&wt, &changes)
                .unwrap();
            wt.tracked_tree_fingerprint("nfu.lock").unwrap()
        };
        assert_ne!(fp_dirty_src, fp_clean);

        run_git_checked(root, &["commit", "-am", "commit tracked edit"]).unwrap();
        let head3 = adapter.head_sha().unwrap();
        let fp_committed_src = {
            let wt = adapter.create_worktree(&head3).unwrap();
            wt.tracked_tree_fingerprint("nfu.lock").unwrap()
        };
        assert_eq!(fp_committed_src, fp_dirty_src);

        // Untracked file changes do not affect tracked_tree_fingerprint, while symlink target changes do.
        fs::write(root.join("untracked.nix"), "ignored\n").unwrap();
        let fp_with_untracked = {
            let wt = adapter.create_worktree(&head3).unwrap();
            wt.tracked_tree_fingerprint("nfu.lock").unwrap()
        };
        assert_eq!(fp_with_untracked, fp_committed_src);

        fs::remove_file(root.join("link.nix")).unwrap();
        std::os::unix::fs::symlink("local.nix", root.join("link.nix")).unwrap();
        let fp_symlink_edit = {
            let wt = adapter.create_worktree(&head3).unwrap();
            let changes = adapter.dirty_tracked_files().unwrap();
            adapter
                .overlay_local_tracked_changes(&wt, &changes)
                .unwrap();
            wt.tracked_tree_fingerprint("nfu.lock").unwrap()
        };
        assert_ne!(fp_symlink_edit, fp_committed_src);
    }

    #[test]
    fn checkout_and_worktree_give_the_same_source_digest() {
        type Edit = fn(&Path);
        fn git(root: &Path, args: &[&str]) {
            run_git_checked(root, args).unwrap();
        }
        let (dir, adapter) = init_git_repo();
        let root = dir.path();
        let library = init_git_repo().0;
        fs::write(root.join("flake.lock"), "{}\n").unwrap();
        fs::write(root.join("nfu.lock"), "{}\n").unwrap();
        std::os::unix::fs::symlink("tracked.nix", root.join("link.nix")).unwrap();
        git(root, &["add", "flake.lock", "nfu.lock", "link.nix"]);
        let url = library.path().to_str().unwrap();
        let allow = "protocol.file.allow=always";
        git(root, &["-c", allow, "submodule", "add", "-q", url, "sub"]);
        git(root, &["commit", "-m", "locks, link and submodule"]);
        let head = adapter.head_sha().unwrap();

        let digests = || {
            let worktree = adapter.create_worktree(&head).unwrap();
            let changes = adapter.dirty_tracked_files().unwrap();
            adapter
                .overlay_local_tracked_changes(&worktree, &changes)
                .unwrap();
            (
                adapter.tracked_tree_fingerprint("nfu.lock").unwrap(),
                worktree.tracked_tree_fingerprint("nfu.lock").unwrap(),
            )
        };
        let (clean, worktree) = digests();
        assert_eq!(clean, worktree, "unchanged");

        // Every case starts from the commit; `true` means that it is a change
        // of the source.
        let cases: [(&str, Edit, bool); 9] = [
            (
                "modified",
                |root| fs::write(root.join("tracked.nix"), "1\n").unwrap(),
                true,
            ),
            (
                "staged and modified again",
                |root| {
                    fs::write(root.join("tracked.nix"), "1\n").unwrap();
                    git(root, &["add", "tracked.nix"]);
                    fs::write(root.join("tracked.nix"), "2\n").unwrap();
                },
                true,
            ),
            (
                "added",
                |root| {
                    fs::write(root.join("new.nix"), "1\n").unwrap();
                    git(root, &["add", "new.nix"]);
                },
                true,
            ),
            (
                "intent to add",
                |root| {
                    fs::write(root.join("new.nix"), "1\n").unwrap();
                    git(root, &["add", "-N", "new.nix"]);
                },
                true,
            ),
            (
                "deleted",
                |root| fs::remove_file(root.join("tracked.nix")).unwrap(),
                true,
            ),
            (
                "removed from the index",
                |root| git(root, &["rm", "-q", "tracked.nix"]),
                true,
            ),
            (
                "executable",
                |root| {
                    let mode = fs::Permissions::from_mode(0o755);
                    fs::set_permissions(root.join("tracked.nix"), mode).unwrap();
                },
                true,
            ),
            (
                "symlink",
                |root| {
                    fs::remove_file(root.join("link.nix")).unwrap();
                    std::os::unix::fs::symlink("local.nix", root.join("link.nix")).unwrap();
                },
                true,
            ),
            // Nix leaves submodules out of the source.
            (
                "advanced submodule",
                |root| {
                    let sub = root.join("sub");
                    git(&sub, &["config", "user.name", "Test User"]);
                    git(&sub, &["config", "user.email", "test@example.com"]);
                    git(&sub, &["commit", "-q", "--allow-empty", "-m", "advance"]);
                    git(root, &["add", "sub"]);
                },
                false,
            ),
        ];
        for (name, edit, changes_source) in cases {
            edit(root);
            let (checkout, worktree) = digests();
            assert_eq!(checkout, worktree, "{name}");
            assert_eq!(checkout != clean, changes_source, "{name}");
            git(root, &["reset", "-q", "--hard", &head]);
            git(root, &["clean", "-qfd"]);
            git(&root.join("sub"), &["reset", "-q", "--hard", "HEAD"]);
            git(root, &["-c", allow, "submodule", "update", "-q", "--force"]);
        }
    }

    #[test]
    fn show_file_at_has_commits_and_rev_exists_distinguish_absence_from_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.name", "Test User"],
            vec!["config", "user.email", "test@example.com"],
        ] {
            run_git_checked(root, &args).expect("git setup");
        }
        fs::write(root.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        let adapter = GitCliAdapter::from_dir(root).expect("git adapter");

        assert!(!adapter.has_commits().expect("unborn repo"));
        assert!(!adapter.rev_exists("HEAD").expect("unborn HEAD"));

        fs::write(root.join("tracked.nix"), "\"base\"\n").unwrap();
        run_git_checked(root, &["add", "flake.nix", "tracked.nix"]).unwrap();
        run_git_checked(root, &["commit", "-m", "init"]).unwrap();

        assert!(adapter.has_commits().expect("repo has commit"));
        assert!(adapter.rev_exists("HEAD").expect("HEAD exists"));
        assert!(!adapter.rev_exists("HEAD^").expect("root parent absent"));
        assert_eq!(
            adapter.show_file_at("HEAD", "tracked.nix").unwrap(),
            Some("\"base\"\n".to_string())
        );
        assert_eq!(
            adapter.show_file_at("HEAD", "missing-file.nix").unwrap(),
            None
        );

        let err = adapter
            .show_file_at("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef", "tracked.nix")
            .expect_err("bad revision must error");
        assert!(matches!(err, GitError::CommandFailed { .. }), "{err:?}");
    }

    #[test]
    fn overlay_local_tracked_changes_treats_bracket_filenames_literally() {
        let (dir, adapter) = init_git_repo();
        let root = dir.path();

        fs::write(root.join("README.md"), "base\n").unwrap();
        run_git_checked(root, &["add", "README.md"]).unwrap();
        run_git_checked(root, &["commit", "-m", "add README.md"]).unwrap();

        // Add RE[AB]DME.md (matches README.md as a Git pathspec glob).
        fs::write(root.join("RE[AB]DME.md"), "bracket\n").unwrap();
        run_git_checked(root, &["--literal-pathspecs", "add", "RE[AB]DME.md"]).unwrap();

        let head = adapter.head_sha().unwrap();
        let changes = adapter.dirty_tracked_files().unwrap();
        let wt = adapter.create_worktree(&head).unwrap();
        adapter
            .overlay_local_tracked_changes(&wt, &changes)
            .unwrap();

        assert!(
            run_git_checked(
                wt.path(),
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "--error-unmatch",
                    "--",
                    "RE[AB]DME.md"
                ],
            )
            .is_ok(),
            "RE[AB]DME.md must be tracked in the isolated worktree"
        );
        assert!(
            run_git_checked(
                wt.path(),
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "--error-unmatch",
                    "--",
                    "README.md"
                ],
            )
            .is_ok()
        );

        // Commit RE[AB]DME.md, then stage `git rm --cached RE[AB]DME.md` and verify README.md stays tracked.
        run_git_checked(root, &["commit", "-m", "add RE[AB]DME.md"]).unwrap();
        run_git_checked(
            root,
            &["--literal-pathspecs", "rm", "--cached", "RE[AB]DME.md"],
        )
        .unwrap();
        let head2 = adapter.head_sha().unwrap();
        let changes2 = adapter.dirty_tracked_files().unwrap();
        let wt2 = adapter.create_worktree(&head2).unwrap();
        adapter
            .overlay_local_tracked_changes(&wt2, &changes2)
            .unwrap();

        assert!(
            run_git(
                wt2.path(),
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "--error-unmatch",
                    "--",
                    "RE[AB]DME.md"
                ],
            )
            .unwrap()
            .status
            .code()
                != Some(0)
        );
        assert!(
            run_git_checked(
                wt2.path(),
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "--error-unmatch",
                    "--",
                    "README.md"
                ],
            )
            .is_ok(),
            "README.md must remain tracked when removing RE[AB]DME.md"
        );
    }
}
