use std::collections::BTreeMap;
use std::path::Path;

use crate::lockfile::{NfuLock, OverrideEntry};
use crate::shared::signal::check_interrupted;

use super::workspace::{self, GitError, GitWorkspacePort};
use super::{Result, TransactionError};

pub(super) struct CandidateLockPairInput<'a> {
    pub(super) current_flake: Option<&'a str>,
    pub(super) candidate_flake: &'a str,
    pub(super) current_nfu_bytes: Option<&'a str>,
    pub(super) old_nfu_lock: &'a NfuLock,
    pub(super) old_overrides: &'a BTreeMap<String, OverrideEntry>,
    pub(super) selected_overrides: &'a BTreeMap<String, OverrideEntry>,
    pub(super) target_name: &'a str,
    pub(super) multi_target: bool,
}

pub(super) struct CandidateLockPairPlan {
    pub(super) flake_lock_changed: bool,
    pub(super) nfu_lock_changed: bool,
    pub(super) new_nfu_bytes: String,
}

pub(super) fn plan_candidate_lock_pair(
    input: CandidateLockPairInput<'_>,
) -> Result<CandidateLockPairPlan> {
    let flake_lock_changed = input.current_flake != Some(input.candidate_flake);
    let overrides_changed =
        !NfuLock::semantic_overrides_eq(input.old_overrides, input.selected_overrides);
    let should_write_nfu_lock = flake_lock_changed
        || overrides_changed
        || input.current_nfu_bytes.is_none()
        || (input.multi_target && !input.old_nfu_lock.global_overrides().is_empty());

    let new_nfu_bytes = match input.current_nfu_bytes {
        Some(current) if !should_write_nfu_lock => current.to_owned(),
        _ => {
            let mut lock = input.old_nfu_lock.clone();
            lock.set_overrides_for_target(
                input.target_name,
                input.multi_target,
                input.selected_overrides.clone(),
            );
            lock.validate_paths(input.target_name)?;
            lock.to_pretty_string()?
        }
    };
    let nfu_lock_changed = input.current_nfu_bytes != Some(new_nfu_bytes.as_str());

    Ok(CandidateLockPairPlan {
        flake_lock_changed,
        nfu_lock_changed,
        new_nfu_bytes,
    })
}

pub(super) struct LockPairOutcome {
    pub(super) flake_written: bool,
    pub(super) nfu_written: bool,
}

pub(super) fn write_lock_pair<G: GitWorkspacePort>(
    repo: &G,
    snapshot: Option<&G::Snapshot>,
    lock_file: &str,
    flake_content: Option<&str>,
    nfu_content: Option<&str>,
) -> Result<LockPairOutcome> {
    check_interrupted().map_err(|_| TransactionError::Interrupted)?;
    workspace::check_repo_lock_paths(repo, lock_file)?;
    let flake_path = repo.root().join("flake.lock");
    let nfu_path = repo.root().join(lock_file);

    let cur_flake = match flake_content {
        Some(_) => repo.read_file(&flake_path)?,
        None => None,
    };
    let cur_nfu = match nfu_content {
        Some(_) => repo.read_file(&nfu_path)?,
        None => None,
    };

    let flake_changed = flake_content.is_some_and(|next| cur_flake.as_deref() != Some(next));
    let nfu_changed = nfu_content.is_some_and(|next| cur_nfu.as_deref() != Some(next));

    if let Some(snap) = snapshot {
        repo.verify_snapshot(snap, lock_file)?;
    }

    if let Some(next_flake) = flake_content.filter(|_| flake_changed) {
        repo.write_file(&flake_path, next_flake)?;
    }
    if let Some(next_nfu) = nfu_content.filter(|_| nfu_changed)
        && let Err(write_error) = repo.write_file(&nfu_path, next_nfu)
    {
        if let Some(written_flake) = flake_content.filter(|_| flake_changed) {
            return Err(restore_after_failed_write(
                repo,
                &flake_path,
                cur_flake.as_deref().map(str::as_bytes),
                written_flake.as_bytes(),
                write_error,
            ));
        }
        return Err(write_error.into());
    }

    Ok(LockPairOutcome {
        flake_written: flake_changed,
        nfu_written: nfu_changed,
    })
}

pub(super) fn restore_after_failed_write(
    repo: &impl GitWorkspacePort,
    path: &Path,
    original: Option<&[u8]>,
    written: &[u8],
    write_error: GitError,
) -> TransactionError {
    let recovery = match repo.read_file_bytes(path) {
        Ok(current) if current.as_deref() == Some(written) => match original {
            Some(content) => repo.write_file_bytes(path, content),
            None => repo.remove_file(path),
        },
        Ok(_) => {
            return TransactionError::ConcurrentFileRecovery {
                path: path.to_path_buf(),
                write_error,
            };
        }
        Err(error) => Err(error),
    };
    match recovery {
        Ok(()) => write_error.into(),
        Err(restore_error) => TransactionError::RestoreFile {
            path: path.to_path_buf(),
            write_error,
            restore_error: Box::new(restore_error),
        },
    }
}
