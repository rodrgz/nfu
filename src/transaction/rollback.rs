use std::str::FromStr;

use crate::lockfile::{FlakeLock, NfuLock};

use super::promote::write_lock_pair;
use super::workspace::GitWorkspacePort;
use super::{
    Result, RollbackMode, RollbackOptions, RollbackOutcomeMode, RollbackReport, TransactionDeps,
    TransactionError, short_sha,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn rollback(&self, opts: &RollbackOptions) -> Result<RollbackReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;

        if matches!(opts.mode, RollbackMode::Input(_))
            || !repo.has_commits()?
            || repo.show_file_at("HEAD", "flake.lock")?.is_none()
        {
            self.ensure_flake_lock_present()?;
        }

        let snapshot = repo.capture_snapshot(&config.lock_file)?;
        let baseline = latest_update_baseline(repo, &config.lock_file, &opts.mode)?;
        let baseline_flake_raw =
            repo.show_file_at(&baseline.rev, "flake.lock")?
                .ok_or_else(|| {
                    TransactionError::failure(format!("flake.lock not found at {}", baseline.rev))
                })?;
        let baseline_nfu_raw = match repo.show_file_at(&baseline.rev, &config.lock_file)? {
            Some(content) => content,
            None => NfuLock::empty().to_pretty_string()?,
        };

        let (next_flake, next_nfu): (Option<String>, Option<String>) = match &opts.mode {
            RollbackMode::All => (Some(baseline_flake_raw), Some(baseline_nfu_raw)),
            RollbackMode::Input(input_name) => {
                let cur_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
                let base_lock = FlakeLock::from_str(&baseline_flake_raw).map_err(|e| {
                    TransactionError::failure(format!("{}:flake.lock: {e}", baseline.rev))
                })?;
                let restored = cur_lock.restore_input_from(&base_lock, input_name)?;
                let restored_str = restored.to_pretty_string()?;
                // If reverting the primary/secondary input or any input referenced by overrides,
                // also restore nfu.lock for consistency. A corrupted current nfu.lock is treated
                // conservatively as referencing the reverted input so rollback can recover it.
                let cur_nfu_refs = match self.load_nfu_lock(&repo.root().join(&config.lock_file)) {
                    Ok(lock) => lock.references_input(input_name),
                    Err(_) => true,
                };
                // Baseline nfu.lock from an older commit may use an older/absent format; ignore parse errors here.
                let base_nfu_refs = NfuLock::from_str(&baseline_nfu_raw)
                    .is_ok_and(|lock| lock.references_input(input_name));
                let affects_overrides = input_name == &config.inputs.primary
                    || config.inputs.secondary.as_deref() == Some(input_name.as_str())
                    || cur_nfu_refs
                    || base_nfu_refs;
                (
                    Some(restored_str),
                    affects_overrides.then_some(baseline_nfu_raw),
                )
            }
        };

        // Restoring a lock that nothing can read would only move the failure to
        // the next command.
        if let Some(restored) = next_nfu.as_deref()
            && let Err(error) = NfuLock::from_str(restored)
            && repo
                .read_file(&repo.root().join(&config.lock_file))?
                .as_deref()
                != Some(restored)
        {
            return Err(TransactionError::failure(format!(
                "{lock_file} at {rev} can't be read by this version of nfu ({error}), so rollback \
                 left both locks as they are. To go back anyway, restore only flake.lock from that \
                 commit and choose the overrides again:\n  \
                 git restore --source='{rev}' -- ':/flake.lock' && nfu update --locked",
                lock_file = config.lock_file,
                rev = baseline.rev,
            )));
        }

        let outcome = write_lock_pair(
            repo,
            Some(&snapshot),
            &config.lock_file,
            next_flake.as_deref(),
            next_nfu.as_deref(),
        )?;

        let mut changed_paths: Vec<String> = Vec::with_capacity(2);
        if outcome.flake_written {
            changed_paths.push("flake.lock".to_string());
        }
        if outcome.nfu_written {
            changed_paths.push(config.lock_file);
        }

        if changed_paths.is_empty() {
            return Ok(RollbackReport {
                mode: RollbackOutcomeMode::Noop,
                message: "No changes to revert.".to_string(),
            });
        }

        let _ = repo.remove_file(&repo.preview_path());
        let (mode, message) = match baseline.source {
            BaselineSource::Uncommitted => (
                RollbackOutcomeMode::Uncommitted,
                format!(
                    "Reverted uncommitted changes in {} from HEAD.",
                    changed_paths.join(", ")
                ),
            ),
            BaselineSource::PreviousLock(commit) => (
                RollbackOutcomeMode::PreviousLock,
                format!(
                    "Restored {} in working tree to state before commit {}; review with git diff and commit when ready.",
                    changed_paths.join(", "),
                    short_sha(&commit)
                ),
            ),
        };
        Ok(RollbackReport { mode, message })
    }
}

enum BaselineSource {
    Uncommitted,
    PreviousLock(String),
}

struct RollbackBaseline {
    source: BaselineSource,
    rev: String,
}

fn latest_update_baseline(
    repo: &impl GitWorkspacePort,
    lock_file: &str,
    mode: &RollbackMode,
) -> Result<RollbackBaseline> {
    let flake_dirty = repo.is_file_dirty("flake.lock")?;
    let nfu_dirty = repo.is_file_dirty(lock_file)?;
    if flake_dirty || nfu_dirty {
        return Ok(RollbackBaseline {
            source: BaselineSource::Uncommitted,
            rev: "HEAD".to_string(),
        });
    }

    let lookup_paths: Vec<&str> = match mode {
        RollbackMode::All => vec!["flake.lock", lock_file],
        RollbackMode::Input(_) => vec!["flake.lock"],
    };
    let last_commit = repo.last_commit_touching(&lookup_paths)?.ok_or_else(|| {
        TransactionError::failure(format!(
            "no commit modifying {} found in Git history to roll back",
            lookup_paths.join(" or ")
        ))
    })?;
    let parent_rev = format!("{last_commit}^");
    if !repo.rev_exists(&parent_rev)? {
        return Err(TransactionError::failure(format!(
            "cannot find parent commit {} for rollback",
            short_sha(&last_commit)
        )));
    }
    Ok(RollbackBaseline {
        source: BaselineSource::PreviousLock(last_commit),
        rev: parent_rev,
    })
}
