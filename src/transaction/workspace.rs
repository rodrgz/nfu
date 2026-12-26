use std::fmt::Write;
use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum GitError {
    #[error("git command interrupted by signal")]
    Interrupted,
    #[error("failed to start git: {0}")]
    Process(String),
    #[error("git {args} failed (exit {status:?}): {details}")]
    CommandFailed {
        args: String,
        status: Option<i32>,
        details: String,
    },
    #[error("filesystem error: {0}")]
    Filesystem(String),
    #[error("run-lock error: {0}")]
    RunLock(String),
    #[error("{0}")]
    Message(String),
}

impl GitError {
    pub(crate) fn is_interrupted(&self) -> bool {
        matches!(self, Self::Interrupted)
    }
}

type Result<T> = std::result::Result<T, GitError>;

pub(crate) trait DiagnosticStorePort {
    fn existing_path(&self) -> Option<PathBuf>;
    fn write(&self, content: &str) -> std::result::Result<PathBuf, String>;
    fn clear(&self);
}

pub(super) fn check_repo_lock_paths(repo: &impl GitWorkspacePort, lock_file: &str) -> Result<()> {
    for file in ["flake.lock", lock_file] {
        repo.check_safe_path(Path::new(file))?;
    }
    Ok(())
}

pub(super) fn check_worktree_lock_paths(
    worktree: &impl WorktreeHandle,
    lock_file: &str,
) -> Result<()> {
    for file in ["flake.lock", lock_file] {
        worktree.check_safe_path(Path::new(file))?;
    }
    Ok(())
}

pub(crate) trait WorktreeHandle {
    fn path(&self) -> &Path;
    fn ensure_tracked_in_worktree(&self, path: &str) -> Result<()>;
    fn check_safe_path(&self, relative_path: &Path) -> Result<()>;
}

pub(crate) trait GitWorkspacePort {
    type Worktree: WorktreeHandle;
    type Snapshot;
    type RunLock;

    fn root(&self) -> &Path;
    fn read_file(&self, path: &Path) -> Result<Option<String>>;
    fn write_file(&self, path: &Path, content: &str) -> Result<()>;
    fn file_exists(&self, path: &Path) -> bool;
    fn check_safe_path(&self, relative_path: &Path) -> Result<()>;
    fn acquire_run_lock(&self) -> Result<Self::RunLock>;
    fn head_sha(&self) -> Result<String>;
    fn has_commits(&self) -> bool;
    fn ensure_index_clean(&self) -> Result<()>;
    fn is_tracked(&self, path: &str) -> bool;
    fn is_file_dirty(&self, path: &str) -> Result<bool>;
    fn dirty_tracked_files(&self) -> Result<Vec<PathBuf>>;
    fn capture_snapshot(&self, lock_file: &str) -> Result<Self::Snapshot>;
    fn snapshot_head<'a>(&self, snapshot: &'a Self::Snapshot) -> &'a str;
    fn verify_snapshot(&self, snapshot: &Self::Snapshot, lock_file: &str) -> Result<()>;
    fn read_ref(&self, reference: &str) -> Option<String>;
    fn update_validated_ref(&self, target: &str, commit: &str) -> Result<()>;
    fn stage_and_commit(&self, paths: &[&str], message: &str) -> Result<String>;
    fn create_worktree(&self, commit: &str) -> Result<Self::Worktree>;
    fn overlay_local_tracked_changes(
        &self,
        worktree: &Self::Worktree,
        paths: &[PathBuf],
    ) -> Result<()>;
    fn show_file_at(&self, commit: &str, path: &str) -> Result<Option<String>>;
    fn commit_subject(&self, commit: &str) -> Result<String>;
    fn commit_changed_files(&self, commit: &str) -> Result<Vec<String>>;
    fn rev_exists(&self, rev: &str) -> bool;
    fn recent_commits_with_distinct_lock(&self, limit: usize) -> Result<Vec<String>>;
}

pub(crate) fn validated_ref_name(target: &str) -> String {
    // An underscore in an old ref might have replaced a different character.
    if !target.is_empty()
        && target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.@".contains(&b))
        && !target.starts_with('.')
        && !target.ends_with('.')
        && !target.ends_with(".lock")
        && !target.contains("..")
    {
        return format!("refs/nfu/validated/{target}");
    }
    // '%' never occurred in legacy refs. Encode every byte, including '%'.
    let mut reference = String::from("refs/nfu/validated/%");
    for byte in target.bytes() {
        write!(reference, "{byte:02x}").expect("writing to String");
    }
    reference
}

pub(super) fn legacy_ref_name(target: &str) -> String {
    let sanitized: String = target
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '@') {
                character
            } else {
                '_'
            }
        })
        .collect();
    format!("refs/nfu/validated/{sanitized}")
}

#[cfg(test)]
mod tests {
    use super::validated_ref_name;
    #[test]
    fn ref_names_keep_simple_targets_and_escape_ambiguous_names() {
        assert_eq!(validated_ref_name("lambda"), "refs/nfu/validated/lambda");
        let names = [
            "a/b",
            "a_b",
            "a..b",
            "a.lock",
            "a%b",
            "a b",
            "host@home",
            "λ",
        ];
        let unique = names
            .map(validated_ref_name)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(unique.len(), names.len());
        assert!(
            unique
                .iter()
                .all(|r| !r.contains("..") && !r.ends_with(".lock"))
        );
    }
}
