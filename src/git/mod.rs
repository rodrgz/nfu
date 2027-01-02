use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::lockfile::NFU_LOCK_FILE;
use crate::shared::failure::FailureKind;
use crate::shared::fs_atomic::{self, FsError};
use crate::shared::process::{CommandOutput, ProcessError, run_command, run_command_with_env};
use crate::shared::run_lock::RunLock;
use crate::shared::{short_sha, signal};
use crate::transaction::workspace::{GitError, GitWorkspacePort};

mod diagnostics;
mod worktree;

pub(crate) use diagnostics::DiagnosticLog;
pub(crate) use worktree::WorktreeGuard;

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseSnapshot {
    head_sha: String,
    flake_lock_hash: Option<blake3::Hash>,
    nfu_lock_hash: Option<blake3::Hash>,
}

impl BaseSnapshot {
    pub(crate) fn capture(repository: &GitCliAdapter) -> Result<Self, GitError> {
        repository.check_file_path(Path::new("flake.lock"))?;
        repository.check_file_path(Path::new(NFU_LOCK_FILE))?;
        Ok(Self {
            head_sha: repository.head_sha()?,
            flake_lock_hash: fs_atomic::file_hash(&repository.root().join("flake.lock"))?,
            nfu_lock_hash: fs_atomic::file_hash(&repository.root().join(NFU_LOCK_FILE))?,
        })
    }

    pub(crate) fn verify_intact(&self, repository: &GitCliAdapter) -> Result<(), GitError> {
        let current = Self::capture(repository)?;
        if current.head_sha != self.head_sha {
            return Err(GitError::Message(format!(
                "base repository HEAD changed concurrently ({} -> {}); aborting transaction",
                short_sha(&self.head_sha),
                short_sha(&current.head_sha)
            )));
        }
        self.verify_hashes(current.flake_lock_hash, current.nfu_lock_hash)
    }

    fn verify_hashes(
        &self,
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
                "{NFU_LOCK_FILE} changed concurrently; aborting transaction"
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

/// What is at a directory.
enum Located {
    Flake(GitCliAdapter),
    /// No Git flake, and why.
    Outside(GitError),
}

impl GitCliAdapter {
    /// The repository of the current directory, or else the one `FLAKE` names.
    /// A repository that is there and can't be read is an error, because going
    /// on with `FLAKE` would change another one.
    pub(crate) fn discover() -> Result<Self, GitError> {
        const HINT: &str = "run nfu inside a Git flake repository (or set FLAKE)";
        let current = env::current_dir()
            .map_err(|source| GitError::Message(format!("{HINT}: {source}")))
            .map_or_else(
                |error| Ok(Located::Outside(error)),
                |current| Self::locate(&current),
            );
        let error = match current? {
            Located::Flake(repository) => return Ok(repository),
            Located::Outside(error) => error,
        };
        if let Some(flake) = env::var_os("FLAKE").filter(|flake| !flake.is_empty()) {
            return Self::from_flake_variable(Path::new(&flake));
        }
        Err(match error {
            GitError::CommandFailed { details, .. } => {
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
        match Self::locate(directory)? {
            Located::Flake(repository) => Ok(repository),
            Located::Outside(error) => Err(error),
        }
    }

    fn locate(directory: &Path) -> Result<Located, GitError> {
        let root = match rev_parse_path(directory, &["--show-toplevel"]) {
            Ok(root) => root,
            // What Git says where there is no repository, or one without files.
            // For a broken one or one owned by someone else it says more.
            Err(GitError::CommandFailed {
                args,
                status,
                details,
            }) if details.contains("not a git repository (or any")
                || details.contains("must be run in a work tree") =>
            {
                return Ok(Located::Outside(GitError::CommandFailed {
                    args,
                    status,
                    details,
                }));
            }
            Err(error) => return Err(error),
        };
        if !root.join("flake.nix").exists() {
            return Ok(Located::Outside(GitError::Message(format!(
                "flake.nix not found in '{}'",
                root.display()
            ))));
        }
        let git_dir = rev_parse_path(&root, &["--absolute-git-dir"])?;
        let git_common_dir =
            rev_parse_path(&root, &["--path-format=absolute", "--git-common-dir"])?;
        Ok(Located::Flake(Self {
            root,
            git_dir,
            git_common_dir,
        }))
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

    fn state_dir(&self) -> PathBuf {
        self.git_dir.join("nfu")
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
        // As `git worktree list` will show it.
        let directory = fs::canonicalize(temporary.path())
            .map_err(|error| FsError::new("resolve", temporary.path(), error))?;
        let worktree_path = directory.join("wt");
        // First, so that a run killed at any point leaves a record.
        let record = worktree::record(&self.git_common_dir, &worktree_path)?;
        // The user's hooks are for their checkout, not for this throwaway copy.
        let options = [
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
        ]
        .map(OsStr::new);
        let args = [
            &options[..],
            &[worktree_path.as_os_str(), OsStr::new(commit_ref)],
        ]
        .concat();
        // Cleans up if `worktree add` fails.
        let guard = WorktreeGuard::new(self.root.clone(), worktree_path.clone(), record, temporary);
        run_git_checked(&self.root, &args)?;
        Ok(guard)
    }

    fn acquire_run_lock(&self) -> Result<RunLock, GitError> {
        let lock = RunLock::acquire(&self.git_common_dir)?;
        // Every run that owns a worktree holds this lock.
        worktree::remove_abandoned(&self.root, &self.git_common_dir);
        Ok(lock)
    }

    fn has_submodules(&self) -> Result<bool, GitError> {
        Ok(tracked_files(&self.root)?
            .values()
            .any(|&submodule| submodule))
    }

    fn tracked_tree_fingerprint(&self) -> Result<String, GitError> {
        worktree::tracked_tree_fingerprint(&self.root)
    }

    fn capture_snapshot(&self) -> Result<BaseSnapshot, GitError> {
        BaseSnapshot::capture(self)
    }

    fn verify_snapshot(&self, snapshot: &BaseSnapshot) -> Result<(), GitError> {
        snapshot.verify_intact(self)
    }

    fn snapshot_head<'a>(&self, snapshot: &'a BaseSnapshot) -> &'a str {
        snapshot.head()
    }

    fn verify_snapshot_contents(
        &self,
        snapshot: &BaseSnapshot,
        flake: Option<&str>,
        nfu: Option<&str>,
    ) -> Result<(), GitError> {
        snapshot.verify_hashes(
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

    fn entry_exists(&self, path: &Path) -> bool {
        fs::symlink_metadata(self.resolve_path(path)).is_ok()
    }

    fn check_file_path(&self, relative_path: &Path) -> Result<(), GitError> {
        fs_atomic::check_file_path(&self.root, relative_path)?;
        Ok(())
    }

    fn copy_tracked_files(&self, worktree: &WorktreeGuard) -> Result<(), GitError> {
        worktree.copy_tracked_files(&self.root)
    }
}

/// Paths that the index records, each with whether it is a submodule. A path in
/// a merge conflict has several records.
fn tracked_files(repository: &Path) -> Result<BTreeMap<PathBuf, bool>, GitError> {
    let args = ["ls-files", "-z", "--stage"];
    let output = run_git(repository, &args)?;
    if !output.status.success() {
        return Err(command_failed(&args, &output));
    }
    let records = output.stdout.split(|byte| *byte == 0);
    Ok(records
        .filter_map(|record| {
            let path = record.splitn(2, |byte| *byte == b'\t').nth(1)?;
            let path = PathBuf::from(OsStr::from_bytes(path));
            Some((path, record.starts_with(b"160000 ")))
        })
        .collect())
}

/// The path that `git rev-parse` answers, which can have any byte. Git ends it
/// with a newline. Messages are in English, because `locate` reads them.
fn rev_parse_path(cwd: &Path, options: &[&str]) -> Result<PathBuf, GitError> {
    signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
    let args = [&["rev-parse"], options].concat();
    let output = run_command_with_env(cwd, "git", &args, &[("LC_ALL", "C")], false)
        .map_err(map_process_error)?;
    if !output.status.success() {
        return Err(command_failed(&args, &output));
    }
    let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

pub(crate) fn run_git(cwd: &Path, args: &[impl AsRef<OsStr>]) -> Result<CommandOutput, GitError> {
    signal::check_interrupted().map_err(|_| GitError::Interrupted)?;
    run_command(cwd, "git", args, false).map_err(map_process_error)
}

pub(crate) fn run_git_checked(cwd: &Path, args: &[impl AsRef<OsStr>]) -> Result<String, GitError> {
    let output = run_git(cwd, args)?;
    if !output.status.success() {
        return Err(command_failed(args, &output));
    }
    Ok(output.stdout_lossy())
}

fn command_failed(args: &[impl AsRef<OsStr>], output: &CommandOutput) -> GitError {
    let args: Vec<_> = args
        .iter()
        .map(|arg| arg.as_ref().to_string_lossy())
        .collect();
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
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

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

    type Edit = fn(&Path);

    fn git(root: &Path, args: &[&str]) {
        run_git_checked(root, args).expect("git");
    }

    fn write(root: &Path, path: &str, content: &str) {
        fs::write(root.join(path), content).expect("write");
    }

    fn link(root: &Path, path: &str, target: &str) {
        let _ = fs::remove_file(root.join(path));
        symlink(target, root.join(path)).expect("symlink");
    }

    fn set_executable(root: &Path) {
        let mode = fs::Permissions::from_mode(0o755);
        fs::set_permissions(root.join("tracked.nix"), mode).expect("chmod");
    }

    fn add_submodule(root: &Path) {
        let library = init_git_repo().0;
        let url = library.path().to_str().expect("UTF-8 path");
        let allow = "protocol.file.allow=always";
        git(root, &["-c", allow, "submodule", "add", "-q", url, "sub"]);
        git(root, &["commit", "-qm", "submodule"]);
    }

    /// Sends `*.up` files through a clean filter that Git can't undo.
    fn add_clean_filter(root: &Path) {
        git(root, &["config", "filter.upper.clean", "tr a-z A-Z"]);
        write(root, ".gitattributes", "*.up filter=upper\n");
        write(root, "word.up", "quiet\n");
        git(root, &["add", ".gitattributes", "word.up"]);
        git(root, &["commit", "-qm", "filtered"]);
    }

    fn replace_directory_with_file(root: &Path) {
        fs::remove_dir_all(root.join("modules/shell")).expect("remove directory");
        write(root, "modules/shell", "1\n");
    }

    fn replace_directory_with_link(root: &Path) {
        fs::rename(root.join("modules/shell"), root.join("moved")).expect("rename");
        link(root, "modules/shell", "../moved");
    }

    fn replace_file_with_directory(root: &Path) {
        fs::remove_file(root.join("tracked.nix")).expect("remove file");
        fs::create_dir(root.join("tracked.nix")).expect("create directory");
        write(root, "tracked.nix/inner.nix", "1\n");
    }

    fn conflict(root: &Path) {
        git(root, &["checkout", "-qb", "other"]);
        write(root, "tracked.nix", "theirs\n");
        git(root, &["commit", "-qam", "theirs"]);
        git(root, &["checkout", "-q", "main"]);
        write(root, "tracked.nix", "ours\n");
        git(root, &["commit", "-qam", "ours"]);
        let merge = run_git(root, &["merge", "-q", "other"]).expect("git merge");
        assert!(!merge.status.success(), "the merge must conflict");
    }

    /// A committed flake with both locks, a link and a directory.
    fn committed_flake() -> (tempfile::TempDir, GitCliAdapter) {
        let (dir, adapter) = init_git_repo();
        let root = dir.path();
        fs::create_dir_all(root.join("modules/shell")).unwrap();
        write(root, "modules/shell/default.nix", "1\n");
        write(root, "modules/shell/extra.nix", "2\n");
        write(root, "flake.lock", "{}\n");
        write(root, "nfu.lock", "{}\n");
        link(root, "link.nix", "tracked.nix");
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "flake"]);
        (dir, adapter)
    }

    /// The files and links below `root`, without following links: the kind of
    /// each and its bytes.
    fn files_on_disk(root: &Path) -> BTreeMap<PathBuf, (char, Vec<u8>)> {
        fn visit(root: &Path, directory: &Path, found: &mut BTreeMap<PathBuf, (char, Vec<u8>)>) {
            for entry in fs::read_dir(root.join(directory)).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() == ".git" {
                    continue;
                }
                let path = directory.join(entry.file_name());
                let metadata = entry.metadata().unwrap();
                if metadata.is_dir() {
                    visit(root, &path, found);
                } else if metadata.is_symlink() {
                    let target = fs::read_link(entry.path()).unwrap();
                    found.insert(path, ('l', target.into_os_string().into_vec()));
                } else {
                    let executable = metadata.permissions().mode() & 0o100 != 0;
                    let kind = if executable { 'x' } else { 'f' };
                    found.insert(path, (kind, fs::read(entry.path()).unwrap()));
                }
            }
        }
        let mut found = BTreeMap::new();
        visit(root, Path::new(""), &mut found);
        found
    }

    #[test]
    fn the_worktree_has_the_tracked_files_as_they_are_on_disk() {
        let states: &[(&str, Edit)] = &[
            ("unchanged", |_| ()),
            ("edited", |root| write(root, "tracked.nix", "edited\n")),
            ("staged and edited again", |root| {
                write(root, "tracked.nix", "staged\n");
                git(root, &["add", "tracked.nix"]);
                write(root, "tracked.nix", "edited\n");
            }),
            ("staged new file", |root| {
                write(root, "new.nix", "1\n");
                git(root, &["add", "new.nix"]);
            }),
            ("intent to add", |root| {
                write(root, "new.nix", "1\n");
                git(root, &["add", "-N", "new.nix"]);
            }),
            ("deleted", |root| {
                fs::remove_file(root.join("tracked.nix")).unwrap();
            }),
            ("staged deletion", |root| {
                git(root, &["rm", "-q", "tracked.nix"]);
            }),
            ("removed from the index only", |root| {
                git(root, &["rm", "-q", "--cached", "tracked.nix"]);
            }),
            ("directory became a file", replace_directory_with_file),
            ("directory became a file, staged", |root| {
                replace_directory_with_file(root);
                git(root, &["add", "-A"]);
            }),
            ("directory became a link", replace_directory_with_link),
            ("directory became a link, staged", |root| {
                replace_directory_with_link(root);
                git(root, &["add", "-A"]);
            }),
            ("file became a directory", replace_file_with_directory),
            ("file became a directory, staged", |root| {
                replace_file_with_directory(root);
                git(root, &["add", "-A"]);
            }),
            ("executable", set_executable),
            ("executable with core.fileMode=false", |root| {
                git(root, &["config", "core.fileMode", "false"]);
                set_executable(root);
            }),
            ("LF on disk where Git would write CRLF", |root| {
                write(root, ".gitattributes", "*.txt text eol=crlf\n");
                write(root, "notes.txt", "one\ntwo\n");
                git(root, &["add", ".gitattributes", "notes.txt"]);
                git(root, &["commit", "-qm", "notes"]);
            }),
            ("clean filter that can't be undone", add_clean_filter),
            ("ignored but tracked", |root| {
                write(root, ".gitignore", "*.log\n");
                write(root, "kept.log", "1\n");
                git(root, &["add", ".gitignore"]);
                git(root, &["add", "--force", "kept.log"]);
            }),
            ("newline in a name", |root| {
                write(root, "two\nlines.nix", "1\n");
                git(root, &["add", "."]);
            }),
            // APFS refuses such a name.
            #[cfg(target_os = "linux")]
            ("name that is not UTF-8", |root| {
                let name = OsStr::from_bytes(b"caf\xe9.nix");
                fs::write(root.join(name), "1\n").unwrap();
                git(root, &["add", "."]);
            }),
            ("merge conflict", conflict),
            ("submodule", add_submodule),
        ];
        for (name, edit) in states {
            let (dir, adapter) = committed_flake();
            let root = dir.path();
            edit(root);
            let index = fs::read(root.join(".git/index")).unwrap();

            let head = adapter.head_sha().unwrap();
            let worktree = adapter.create_worktree(&head).unwrap();
            adapter.copy_tracked_files(&worktree).unwrap();

            let tracked = tracked_files(root).unwrap();
            let mut expected = files_on_disk(root);
            expected.retain(|path, _| tracked.get(path) == Some(&false));
            assert_eq!(files_on_disk(worktree.path()), expected, "{name}");
            // Nix only sees what the worktree's index lists.
            let listed = tracked_files(worktree.path()).unwrap();
            let listed = listed.iter().filter(|(_, submodule)| !**submodule);
            assert!(listed.map(|(path, _)| path).eq(expected.keys()), "{name}");
            for (path, submodule) in &tracked {
                if *submodule {
                    let directory = fs::read_dir(worktree.path().join(path)).unwrap();
                    assert_eq!(directory.count(), 0, "{name}");
                }
            }
            assert_eq!(
                adapter.tracked_tree_fingerprint().unwrap(),
                worktree.tracked_tree_fingerprint().unwrap(),
                "{name}"
            );
            assert_eq!(fs::read(root.join(".git/index")).unwrap(), index, "{name}");
        }
    }

    #[test]
    fn the_digest_follows_the_tracked_files_on_disk() {
        // `true` means that the digest changes.
        let cases: &[(&str, Edit, bool)] = &[
            ("edit", |root| write(root, "tracked.nix", "1\n"), true),
            (
                "edit that a clean filter hides",
                |root| {
                    write(root, "word.up", "QUIET\n");
                    git(root, &["diff", "--quiet", "--", "word.up"]);
                },
                true,
            ),
            ("executable", set_executable, true),
            (
                "another link target",
                |root| link(root, "link.nix", "local.nix"),
                true,
            ),
            (
                "deletion",
                |root| fs::remove_file(root.join("tracked.nix")).unwrap(),
                true,
            ),
            (
                "edit of flake.lock",
                |root| write(root, "flake.lock", "1\n"),
                false,
            ),
            (
                "edit of the override lock",
                |root| write(root, "nfu.lock", "1\n"),
                false,
            ),
            (
                "untracked file",
                |root| write(root, "untracked.nix", "1\n"),
                false,
            ),
            (
                "commit of the same files",
                |root| git(root, &["commit", "-qam", "same"]),
                false,
            ),
            // Nix leaves submodules out of the source.
            (
                "submodule at another commit",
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
        for (name, edit, changes) in cases {
            let (dir, adapter) = committed_flake();
            let root = dir.path();
            add_submodule(root);
            add_clean_filter(root);
            write(root, "local.nix", "not committed yet\n");
            let before = adapter.tracked_tree_fingerprint().unwrap();
            edit(root);
            let after = adapter.tracked_tree_fingerprint().unwrap();
            assert_eq!(before != after, *changes, "{name}");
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
    fn copy_tracked_files_treats_bracket_filenames_literally() {
        let (dir, adapter) = init_git_repo();
        let root = dir.path();

        fs::write(root.join("README.md"), "base\n").unwrap();
        run_git_checked(root, &["add", "README.md"]).unwrap();
        run_git_checked(root, &["commit", "-m", "add README.md"]).unwrap();

        // Add RE[AB]DME.md (matches README.md as a Git pathspec glob).
        fs::write(root.join("RE[AB]DME.md"), "bracket\n").unwrap();
        run_git_checked(root, &["--literal-pathspecs", "add", "RE[AB]DME.md"]).unwrap();

        let head = adapter.head_sha().unwrap();
        let wt = adapter.create_worktree(&head).unwrap();
        adapter.copy_tracked_files(&wt).unwrap();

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
        let wt2 = adapter.create_worktree(&head2).unwrap();
        adapter.copy_tracked_files(&wt2).unwrap();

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
