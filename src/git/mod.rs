use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::shared::failure::FailureKind;
use crate::shared::fs_atomic::{self, FsError};
use crate::shared::process::{CommandOutput, ProcessError, run_command};
use crate::shared::run_lock::RunLock;
use crate::shared::signal;
use crate::transaction::workspace::{GitError, GitWorkspacePort};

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
            "--no-checkout",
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
        Ok(tracked_files(&self.root)?
            .values()
            .any(|&submodule| submodule))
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

    fn copy_tracked_files(&self, worktree: &WorktreeGuard) -> Result<(), GitError> {
        worktree.copy_tracked_files(&self.root)
    }
}

/// Paths that the index records, each with whether it is a submodule. A path in
/// a merge conflict has several records.
fn tracked_files(repository: &Path) -> Result<BTreeMap<PathBuf, bool>, GitError> {
    use std::os::unix::ffi::OsStrExt;

    let args = ["ls-files", "-z", "--stage"];
    let output = run_git(repository, &args)?;
    if !output.status.success() {
        return Err(command_failed(&args, &output));
    }
    let records = output.stdout.split(|byte| *byte == 0);
    Ok(records
        .filter_map(|record| {
            let path = record.splitn(2, |byte| *byte == b'\t').nth(1)?;
            let path = PathBuf::from(std::ffi::OsStr::from_bytes(path));
            Some((path, record.starts_with(b"160000 ")))
        })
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
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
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
                let name = std::ffi::OsStr::from_bytes(b"caf\xe9.nix");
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
                adapter.tracked_tree_fingerprint("nfu.lock").unwrap(),
                worktree.tracked_tree_fingerprint("nfu.lock").unwrap(),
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
            let before = adapter.tracked_tree_fingerprint("nfu.lock").unwrap();
            edit(root);
            let after = adapter.tracked_tree_fingerprint("nfu.lock").unwrap();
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
