use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Once};

use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::flag;
use tempfile::TempDir;

static INTERRUPTED: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));
static SIGNAL_HANDLERS_INSTALLED: Once = Once::new();

pub fn install_signal_handlers() {
    SIGNAL_HANDLERS_INSTALLED.call_once(|| {
        // On a second SIGINT/SIGTERM while cleaning up or stuck in a subprocess,
        // terminate immediately with the standard signal exit code.
        let _ = flag::register_conditional_shutdown(SIGINT, 130, Arc::clone(&INTERRUPTED));
        let _ = flag::register_conditional_shutdown(SIGTERM, 143, Arc::clone(&INTERRUPTED));
        let _ = flag::register(SIGINT, Arc::clone(&INTERRUPTED));
        let _ = flag::register(SIGTERM, Arc::clone(&INTERRUPTED));
    });
}

pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub fn check_interrupted() -> Result<(), String> {
    if is_interrupted() {
        Err("operation interrupted by signal; temporary state cleaned up".to_string())
    } else {
        Ok(())
    }
}

pub struct RunLock {
    _file: File,
    path: PathBuf,
}

impl RunLock {
    pub fn acquire(git_common_dir: &Path) -> Result<Self, String> {
        let dir = git_common_dir.join("nfu");
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create '{}': {}", dir.display(), e))?;
        let path = dir.join("run.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("failed to open lock '{}': {}", path.display(), e))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file, path }),
            Err(TryLockError::WouldBlock) => Err(format!(
                "another nfu instance is already running (lock held on '{}')",
                path.display()
            )),
            Err(TryLockError::Error(e)) => {
                Err(format!("failed to acquire lock '{}': {}", path.display(), e))
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Debug, Clone)]
pub struct RepoContext {
    pub root: PathBuf,
    pub git_common_dir: PathBuf,
}

impl RepoContext {
    pub fn discover() -> Result<Self, String> {
        if let Ok(cwd) = env::current_dir() {
            if let Ok(ctx) = Self::from_dir(&cwd) {
                return Ok(ctx);
            }
        }
        if let Ok(flake_env) = env::var("FLAKE") {
            let p = PathBuf::from(&flake_env);
            if let Ok(ctx) = Self::from_dir(&p) {
                return Ok(ctx);
            }
        }
        Err("execute nfu inside a Git flake repository (or set FLAKE to its path)".to_string())
    }

    pub fn from_dir(dir: &Path) -> Result<Self, String> {
        let top = run_git_checked(dir, &["rev-parse", "--show-toplevel"])?;
        let root = PathBuf::from(top.trim());
        if !root.join("flake.nix").exists() {
            return Err(format!("flake.nix not found in '{}'", root.display()));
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

    pub fn head_sha(&self) -> Result<String, String> {
        Ok(run_git_checked(&self.root, &["rev-parse", "HEAD"])?
            .trim()
            .to_string())
    }

    pub fn has_commits(&self) -> bool {
        run_git(&self.root, &["rev-parse", "--verify", "HEAD"])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn ensure_index_clean(&self) -> Result<(), String> {
        let out = run_git(&self.root, &["diff", "--cached", "--quiet", "--"])?;
        if !out.status.success() {
            return Err(
                "there are staged changes in Git; commit or unstage them before running nfu"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn is_tracked(&self, rel_path: &str) -> bool {
        run_git(&self.root, &["ls-files", "--error-unmatch", "--", rel_path])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn is_file_dirty(&self, rel_path: &str) -> Result<bool, String> {
        if !self.is_tracked(rel_path) {
            return Ok(false);
        }
        let out = run_git(&self.root, &["diff", "--quiet", "--", rel_path])?;
        Ok(!out.status.success())
    }

    pub fn dirty_tracked_files(&self) -> Result<Vec<String>, String> {
        let out = run_git_checked(&self.root, &["diff", "--name-only"])?;
        Ok(out
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect())
    }

    pub fn validated_ref_name(target: &str) -> String {
        let sanitized: String = target
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!("refs/nfu/validated/{}", sanitized)
    }

    pub fn get_validated_commit(&self, target: &str) -> Option<String> {
        let ref_name = Self::validated_ref_name(target);
        run_git(&self.root, &["rev-parse", "--verify", &ref_name])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn update_validated_ref(&self, target: &str, commit_sha: &str) -> Result<(), String> {
        let ref_name = Self::validated_ref_name(target);
        run_git_checked(&self.root, &["update-ref", &ref_name, commit_sha])?;
        Ok(())
    }

    pub fn show_file_at(&self, rev: &str, rel_path: &str) -> Result<Option<String>, String> {
        let spec = format!("{}:{}", rev, rel_path);
        let out = run_git(&self.root, &["show", &spec])?;
        if out.status.success() {
            Ok(Some(String::from_utf8_lossy(&out.stdout).to_string()))
        } else {
            Ok(None)
        }
    }

    pub fn commit_subject(&self, rev: &str) -> Result<String, String> {
        Ok(run_git_checked(&self.root, &["log", "-1", "--format=%s", rev])?
            .trim()
            .to_string())
    }

    pub fn commit_changed_files(&self, rev: &str) -> Result<Vec<String>, String> {
        let out = run_git_checked(
            &self.root,
            &["diff-tree", "--root", "--no-commit-id", "--name-only", "-r", rev],
        )?;
        Ok(out
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect())
    }

    pub fn rev_exists(&self, rev: &str) -> bool {
        run_git(&self.root, &["rev-parse", "--verify", rev])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn recent_commits_with_distinct_lock(&self, limit: usize) -> Result<Vec<String>, String> {
        let out = run_git_checked(&self.root, &["rev-list", "--max-count=30", "HEAD"])?;
        let mut results = Vec::new();
        let mut last_hash: Option<blake3::Hash> = None;
        for line in out.lines() {
            let sha = line.trim();
            if sha.is_empty() {
                continue;
            }
            if let Some(lock_content) = self.show_file_at(sha, "flake.lock")? {
                let h = blake3::hash(lock_content.as_bytes());
                if last_hash != Some(h) {
                    results.push(sha.to_string());
                    last_hash = Some(h);
                    if results.len() >= limit {
                        break;
                    }
                }
            }
        }
        Ok(results)
    }

    pub fn stage_and_commit(&self, paths: &[&str], message: &str) -> Result<String, String> {
        let mut add_args = vec!["add", "--"];
        add_args.extend_from_slice(paths);
        run_git_checked(&self.root, &add_args)?;

        let mut diff_args = vec!["diff", "--cached", "--quiet", "--"];
        diff_args.extend_from_slice(paths);
        let diff_out = run_git(&self.root, &diff_args)?;
        if diff_out.status.success() {
            return Err("no staged changes to commit".to_string());
        }

        run_git_checked(&self.root, &["commit", "-m", message])?;
        self.head_sha()
    }

    pub fn create_worktree(&self, commit_ref: &str) -> Result<WorktreeGuard, String> {
        check_interrupted()?;
        let temp_dir = tempfile::Builder::new()
            .prefix("nfu-worktree-")
            .tempdir()
            .map_err(|e| format!("failed to create temporary worktree dir: {}", e))?;
        let wt_path = temp_dir.path().join("wt");
        let path_str = wt_path.to_string_lossy().to_string();
        run_git_checked(
            &self.root,
            &["worktree", "add", "--detach", &path_str, commit_ref],
        )?;
        Ok(WorktreeGuard {
            repo_root: self.root.clone(),
            path: wt_path,
            _temp_dir: temp_dir,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseSnapshot {
    pub head_sha: String,
    pub flake_lock_hash: Option<blake3::Hash>,
    pub nfu_lock_hash: Option<blake3::Hash>,
}

impl BaseSnapshot {
    pub fn capture(repo: &RepoContext, lock_file: &str) -> Result<Self, String> {
        Ok(Self {
            head_sha: repo.head_sha()?,
            flake_lock_hash: file_hash(&repo.root.join("flake.lock"))?,
            nfu_lock_hash: file_hash(&repo.root.join(lock_file))?,
        })
    }

    pub fn verify_intact(&self, repo: &RepoContext, lock_file: &str) -> Result<(), String> {
        repo.ensure_index_clean()?;
        let current = Self::capture(repo, lock_file)?;
        if current.head_sha != self.head_sha {
            return Err(format!(
                "base repository HEAD changed concurrently ({} -> {}); aborting promotion to avoid overwriting changes",
                &self.head_sha[..self.head_sha.len().min(8)],
                &current.head_sha[..current.head_sha.len().min(8)]
            ));
        }
        if current.flake_lock_hash != self.flake_lock_hash {
            return Err(
                "flake.lock changed concurrently while validating; aborting promotion".to_string(),
            );
        }
        if current.nfu_lock_hash != self.nfu_lock_hash {
            return Err(format!(
                "{} changed concurrently while validating; aborting promotion",
                lock_file
            ));
        }
        Ok(())
    }
}

pub struct WorktreeGuard {
    repo_root: PathBuf,
    path: PathBuf,
    _temp_dir: TempDir,
}

impl WorktreeGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Ensures a file written inside the isolated worktree is visible to Git flake evaluation.
    pub fn ensure_tracked_in_worktree(&self, rel_path: &str) -> Result<(), String> {
        let out = run_git(&self.path, &["ls-files", "--error-unmatch", "--", rel_path])?;
        if !out.status.success() {
            run_git_checked(&self.path, &["add", "--", rel_path])?;
        }
        Ok(())
    }

    /// Copies modified tracked files from the main working tree into the isolated worktree
    /// (used by `nfu retry` so local module edits and local flake.lock changes are validated).
    pub fn overlay_local_tracked_changes(
        &self,
        repo: &RepoContext,
        dirty_files: &[String],
    ) -> Result<(), String> {
        for rel in dirty_files {
            let src = repo.root.join(rel);
            let dst = self.path.join(rel);
            if src.exists() {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!("failed to create dir '{}': {}", parent.display(), e)
                    })?;
                }
                fs::copy(&src, &dst).map_err(|e| {
                    format!(
                        "failed to copy '{}' into worktree: {}",
                        src.display(),
                        e
                    )
                })?;
            } else if dst.exists() {
                fs::remove_file(&dst).map_err(|e| {
                    format!(
                        "failed to mirror deletion of '{}' in worktree: {}",
                        rel, e
                    )
                })?;
            }
        }
        Ok(())
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        let path_str = self.path.to_string_lossy().to_string();
        let _ = run_git(&self.repo_root, &["worktree", "remove", "--force", &path_str]);
        let _ = run_git(&self.repo_root, &["worktree", "prune"]);
    }
}

pub fn atomic_write_file(dest: &Path, content: &str) -> Result<(), String> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory '{}': {}", parent.display(), e))?;

    let target_perms = fs::metadata(dest)
        .ok()
        .map(|m| m.permissions())
        .unwrap_or_else(|| fs::Permissions::from_mode(0o644));

    let mut tmp = tempfile::Builder::new()
        .prefix(".nfu.tmp.")
        .tempfile_in(parent)
        .map_err(|e| format!("failed to create temp file in '{}': {}", parent.display(), e))?;
    tmp.write_all(content.as_bytes())
        .map_err(|e| format!("failed to write temp file '{}': {}", tmp.path().display(), e))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("failed to sync temp file '{}': {}", tmp.path().display(), e))?;
    let _ = tmp.as_file().set_permissions(target_perms);
    tmp.persist(dest).map_err(|e| {
        format!(
            "failed to atomically replace '{}': {}",
            dest.display(),
            e.error
        )
    })?;
    Ok(())
}

pub fn file_hash(path: &Path) -> Result<Option<blake3::Hash>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path)
        .map_err(|e| format!("failed to read '{}': {}", path.display(), e))?;
    Ok(Some(blake3::hash(&bytes)))
}

pub fn run_git(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .map_err(|e| format!("failed to execute git {:?}: {}", args, e))
}

pub fn run_git_checked(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = run_git(cwd, args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "git {} failed (exit {:?}): {}{}",
            args.join(" "),
            out.status.code(),
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!("\n{}", stdout.trim())
            }
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_lock_blocks_concurrent_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let _first = RunLock::acquire(tmp.path()).expect("first lock succeeds");
        let second = RunLock::acquire(tmp.path());
        assert!(second.is_err());
        assert!(second.err().unwrap().contains("already running"));
    }

    #[test]
    fn atomic_write_and_blake3_hash_work() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested/file.txt");
        atomic_write_file(&path, "hello world").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello world");
        assert_eq!(
            file_hash(&path).unwrap(),
            Some(blake3::hash(b"hello world"))
        );
    }
}
