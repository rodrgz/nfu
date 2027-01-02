use std::fmt::Write as _;
use std::str::FromStr;

use crate::lockfile::{FlakeLock, NFU_LOCK_FILE, NfuLock};

use super::plan::SavedRuns;
use super::promote::write_lock_pair;
use super::workspace::{self, GitWorkspacePort};
use super::{
    Result, RollbackMode, RollbackOptions, RollbackOutcomeMode, RollbackReport, TransactionDeps,
    TransactionError,
};
use crate::shared::short_sha;

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn rollback(&self, opts: &RollbackOptions) -> Result<RollbackReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        // No configuration is read: rollback has to work while the flake is
        // broken, so the lock files say what depends on what.
        workspace::check_repo_lock_paths(repo)?;

        if matches!(opts.mode, RollbackMode::Input(_))
            || !repo.has_commits()?
            || repo.show_file_at("HEAD", "flake.lock")?.is_none()
        {
            self.ensure_flake_lock_present()?;
        }

        let snapshot = repo.capture_snapshot()?;
        let baseline = latest_update_baseline(repo, &opts.mode)?;
        let baseline_flake_raw =
            repo.show_file_at(&baseline.rev, "flake.lock")?
                .ok_or_else(|| {
                    TransactionError::failure(format!("flake.lock not found at {}", baseline.rev))
                })?;
        let baseline_nfu_raw = match repo.show_file_at(&baseline.rev, NFU_LOCK_FILE)? {
            Some(content) => content,
            None => NfuLock::empty().to_pretty_string()?,
        };

        let (next_flake, next_nfu): (String, Option<String>) = match &opts.mode {
            RollbackMode::All => (baseline_flake_raw, Some(baseline_nfu_raw)),
            RollbackMode::Input(input_name) => {
                let cur_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
                let base_lock = FlakeLock::from_str(&baseline_flake_raw).map_err(|e| {
                    TransactionError::failure(format!("{}:flake.lock: {e}", baseline.rev))
                })?;
                let restored = cur_lock.restore_input_from(&base_lock, input_name)?;
                let restored_str = restored.to_pretty_string()?;
                // nfu.lock is restored too when the overrides of a target, now
                // or at the baseline, depend on the input. A lock that can't be
                // read might, so it counts: a current one can then be recovered,
                // and one at the baseline stops the rollback below.
                let current_depends = self
                    .load_nfu_lock(&repo.root().join(NFU_LOCK_FILE))
                    .ok()
                    .is_none_or(|lock| lock.references_input(input_name));
                let baseline_depends = NfuLock::from_str(&baseline_nfu_raw)
                    .ok()
                    .is_none_or(|lock| lock.references_input(input_name));
                let affects_overrides = current_depends || baseline_depends;
                (restored_str, affects_overrides.then_some(baseline_nfu_raw))
            }
        };

        // Restoring a lock that nothing can read would only move the failure to
        // the next command.
        if let Some(restored) = next_nfu.as_deref()
            && let Err(error) = NfuLock::from_str(restored)
            && repo.read_file(&repo.root().join(NFU_LOCK_FILE))?.as_deref() != Some(restored)
        {
            return Err(TransactionError::failure(format!(
                "{NFU_LOCK_FILE} at {rev} can't be read by this version of nfu ({error}), so rollback \
                 left both locks as they are. To go back anyway, restore only flake.lock from that \
                 commit and choose the overrides again:\n  \
                 git restore --source='{rev}' -- ':/flake.lock' && nfu update --locked",
                rev = baseline.rev,
            )));
        }

        let outcome = write_lock_pair(repo, &snapshot, &next_flake, next_nfu.as_deref())?;

        let mut changed_paths: Vec<String> = Vec::with_capacity(2);
        if outcome.flake_written {
            changed_paths.push("flake.lock".to_string());
        }
        if outcome.nfu_written {
            changed_paths.push(NFU_LOCK_FILE.to_string());
        }

        if changed_paths.is_empty() {
            let message = match &opts.mode {
                RollbackMode::Input(name) => format!(
                    "No uncommitted change of input '{name}' to revert. Commit or restore {NFU_LOCK_FILE} to look further back."
                ),
                RollbackMode::All => "No changes to revert.".to_string(),
            };
            return Ok(RollbackReport {
                mode: RollbackOutcomeMode::Noop,
                message,
            });
        }

        // Best effort: it was made for the locks that were just replaced.
        let _ = SavedRuns { repo }.discard_preview();
        let (mode, message) = match baseline.source {
            BaselineSource::Uncommitted => (
                RollbackOutcomeMode::Uncommitted,
                format!(
                    "Reverted uncommitted changes in {} from HEAD.",
                    changed_paths.join(", ")
                ),
            ),
            BaselineSource::PreviousLock(commit) => {
                let changed = match &opts.mode {
                    RollbackMode::Input(name) => {
                        format!(", the last to change input '{name}'")
                    }
                    RollbackMode::All => String::new(),
                };
                (
                    RollbackOutcomeMode::PreviousLock,
                    format!(
                        "Restored {} in working tree to state before commit {}{changed}; review with git diff and commit when ready.",
                        changed_paths.join(", "),
                        short_sha(&commit)
                    ),
                )
            }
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

impl RollbackBaseline {
    fn uncommitted() -> Self {
        Self {
            source: BaselineSource::Uncommitted,
            rev: "HEAD".to_string(),
        }
    }

    fn before(commit: String) -> Self {
        Self {
            rev: format!("{commit}^"),
            source: BaselineSource::PreviousLock(commit),
        }
    }
}

fn latest_update_baseline(
    repo: &impl GitWorkspacePort,
    mode: &RollbackMode,
) -> Result<RollbackBaseline> {
    let flake_dirty = repo.is_file_dirty("flake.lock")?;
    let nfu_dirty = repo.is_file_dirty(NFU_LOCK_FILE)?;
    if let RollbackMode::Input(input_name) = mode {
        return input_baseline(repo, input_name, flake_dirty, nfu_dirty);
    }
    if flake_dirty || nfu_dirty {
        return Ok(RollbackBaseline::uncommitted());
    }

    let lookup_paths = ["flake.lock", NFU_LOCK_FILE];
    let last_commit = repo
        .commits_touching(&lookup_paths)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            TransactionError::failure(format!(
                "no commit modifying {} found in Git history to roll back",
                lookup_paths.join(" or ")
            ))
        })?;
    if !repo.rev_exists(&format!("{last_commit}^"))? {
        return Err(TransactionError::failure(format!(
            "cannot find parent commit {} for rollback",
            short_sha(&last_commit)
        )));
    }
    Ok(RollbackBaseline::before(last_commit))
}

/// The last step of one input: its uncommitted change, or else the last commit
/// that changed what it resolves to. Changes of other inputs don't count.
fn input_baseline(
    repo: &impl GitWorkspacePort,
    input_name: &str,
    flake_dirty: bool,
    nfu_dirty: bool,
) -> Result<RollbackBaseline> {
    // The override lock is restored whole, so never reach past its
    // uncommitted changes into history.
    if nfu_dirty {
        return Ok(RollbackBaseline::uncommitted());
    }
    let pins = |raw: Option<String>, rev: &str| match raw {
        Some(raw) => FlakeLock::from_str(&raw)
            .and_then(|lock| lock.input_pins(input_name))
            .map_err(|e| TransactionError::failure(format!("{rev}:flake.lock: {e}"))),
        None => Ok(None),
    };
    let pins_at = |rev: &str| pins(repo.show_file_at(rev, "flake.lock")?, rev);
    let current = pins(
        repo.read_file(&repo.root().join("flake.lock"))?,
        "working tree",
    )?;
    if flake_dirty && current != pins_at("HEAD")? {
        return Ok(RollbackBaseline::uncommitted());
    }

    for commit in repo.commits_touching(&["flake.lock"])? {
        let parent = format!("{commit}^");
        if !repo.rev_exists(&parent)? {
            break;
        }
        let before = pins_at(&parent)?;
        if before == pins_at(&commit)? {
            continue;
        }
        // Nothing to restore from before the commit that added the input.
        if before.is_none() {
            break;
        }
        return Ok(RollbackBaseline::before(commit));
    }
    Err(TransactionError::failure(if current.is_none() {
        format!("input '{input_name}' not found in flake.lock")
    } else {
        let mut message = format!(
            "no commit in Git history changed what input '{input_name}' resolves to, so there is nothing to roll back"
        );
        let mut followed: Vec<String> = current
            .iter()
            .flatten()
            .filter_map(|(_, pin)| pin.as_array()?.first()?.as_str())
            .filter(|followed| *followed != input_name)
            .map(|followed| format!("'{followed}'"))
            .collect();
        followed.sort();
        followed.dedup();
        if !followed.is_empty() {
            let _ = write!(
                message,
                ". It follows {}, whose changes count as their own: roll those back, or run nfu rollback without --input for the last update as a whole",
                followed.join(", ")
            );
        }
        message
    }))
}
