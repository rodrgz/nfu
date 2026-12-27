use std::collections::BTreeMap;

use crate::history::{ApprovedBuildRecord, HistoryCommitError, PackageHistoryEntry, PackageSource};
use crate::lockfile::{
    FlakeLock, LockedSource, NfuLock, OverrideEntry, OverrideSource, diff_transitions_with_evidence,
};
use crate::policy::{ManagedPackage, RepoConfig, TargetConfig};
use crate::resolution::{
    CandidateEvalResult, NixFailure, NixFailureKind, discover_packages, resolve_effective_policy,
    run_full_validation,
};
use crate::shared::signal::check_interrupted;
use crate::shared::time::now_utc_iso8601;

use super::workspace::{self, GitWorkspacePort, WorktreeHandle};
use super::{
    InputDiff, Result, RunAction, RunReport, TransactionDeps, TransactionError,
    append_empty_packages_warning,
};

pub(super) struct CandidateLockPairInput<'a> {
    pub(super) current_flake: &'a str,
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
    let flake_lock_changed = input.current_flake != input.candidate_flake;
    let overrides_changed =
        !NfuLock::semantic_overrides_eq(input.old_overrides, input.selected_overrides);
    let should_write_nfu_lock = flake_lock_changed
        || overrides_changed
        || input.current_nfu_bytes.is_none()
        || (input.multi_target && !input.old_nfu_lock.global_overrides().is_empty());

    let mut new_nfu_lock = input.old_nfu_lock.clone();
    if should_write_nfu_lock {
        new_nfu_lock.set_overrides_for_target(
            input.target_name,
            input.multi_target,
            input.selected_overrides.clone(),
        );
    }
    let new_nfu_bytes = new_nfu_lock.to_pretty_string()?;
    let nfu_lock_changed =
        should_write_nfu_lock && input.current_nfu_bytes != Some(new_nfu_bytes.as_str());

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
            match repo.read_file(&flake_path) {
                Ok(current) if current.as_deref() == Some(written_flake) => {
                    let recovery = match cur_flake.as_deref() {
                        Some(prev_flake) => repo.write_file(&flake_path, prev_flake),
                        None => repo.remove_file(&flake_path),
                    };
                    if let Err(restore_error) = recovery {
                        return Err(TransactionError::RestoreFlakeLock {
                            write_error,
                            restore_error,
                        });
                    }
                }
                Ok(_) => {
                    return Err(TransactionError::ConcurrentFlakeLockRecovery { write_error });
                }
                Err(restore_error) => {
                    return Err(TransactionError::RestoreFlakeLock {
                        write_error,
                        restore_error,
                    });
                }
            }
        }
        return Err(write_error.into());
    }

    Ok(LockPairOutcome {
        flake_written: flake_changed,
        nfu_written: nfu_changed,
    })
}

pub(super) struct Promotion<'a, S> {
    pub(super) config: &'a RepoConfig,
    pub(super) target: &'a TargetConfig,
    pub(super) snapshot: &'a S,
    pub(super) old_nfu_lock: &'a NfuLock,
    pub(super) old_overrides: &'a BTreeMap<String, OverrideEntry>,
    pub(super) candidate_bytes: &'a str,
    pub(super) candidate_lock: &'a FlakeLock,
    pub(super) eval: &'a CandidateEvalResult,
    pub(super) input_diffs: Vec<InputDiff>,
    pub(super) action: RunAction,
    pub(super) notes: Vec<String>,
}

pub(super) enum BaselineError {
    Network(String),
    Failed(String),
    Fatal(TransactionError),
}

impl BaselineError {
    fn nix(error: NixFailure) -> Self {
        match error.kind {
            NixFailureKind::NetworkInconclusive => Self::Network(error.format_diagnostic()),
            NixFailureKind::Interrupted => Self::Fatal(TransactionError::Interrupted),
            NixFailureKind::EvalOrBuildFailure => Self::Failed(error.summary),
        }
    }
}

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(super) fn confirm_baseline_build(
        &self,
        config: &RepoConfig,
        target: &TargetConfig,
        commit: &str,
        verbose: bool,
    ) -> std::result::Result<ApprovedBuildRecord, BaselineError> {
        let wt = self
            .prepare_working_tree_worktree(commit, &config.lock_file, false)
            .map_err(|err| match err {
                TransactionError::Interrupted => {
                    BaselineError::Fatal(TransactionError::Interrupted)
                }
                TransactionError::Workspace(git_err) if git_err.is_interrupted() => {
                    BaselineError::Fatal(TransactionError::Interrupted)
                }
                other => BaselineError::Failed(other.to_string()),
            })?;
        let flake_lock = self
            .load_flake_lock(&wt.path().join("flake.lock"))
            .map_err(|e| BaselineError::Failed(e.to_string()))?;
        let nfu_lock = self
            .load_nfu_lock(&wt.path().join(&config.lock_file))
            .map_err(|e| BaselineError::Failed(e.to_string()))?;
        let policy = resolve_effective_policy(self.nix, wt.path(), config, target)
            .map_err(BaselineError::nix)?;
        let primary_locked = flake_lock
            .root_input_locked(&policy.inputs.primary)
            .map_err(|err| BaselineError::Failed(err.to_string()))?;
        let packages = if policy.fallback.enable {
            match discover_packages(self.nix, wt.path(), target, &policy) {
                Ok(packages) => packages,
                Err(err) if err.aborts_resolution() => return Err(BaselineError::nix(err)),
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };

        let overrides = nfu_lock.effective_overrides(&target.name);
        for package in &packages {
            if let Some(OverrideSource::Release { locked }) =
                overrides.get(&package.attr).map(|entry| &entry.source)
            {
                let installable = target
                    .pkg_installable(&package.attr)
                    .map_err(|err| BaselineError::Fatal(err.into()))?;
                let revision = self
                    .nix
                    .eval_raw(wt.path(), &format!("{installable}.passthru.nfuRevision"))
                    .map_err(BaselineError::nix)?;
                if Some(revision.trim()) != locked.rev() {
                    return Err(BaselineError::Failed(format!(
                        "release override for '{}' is not applied by nfu.lib.mkOverlay",
                        package.attr
                    )));
                }
            }
        }
        run_full_validation(
            self.nix,
            wt.path(),
            target,
            policy.build_command.as_deref(),
            verbose,
        )
        .map_err(BaselineError::nix)?;
        build_history_record(
            &target.name,
            None,
            &policy.inputs.primary,
            primary_locked,
            &flake_lock,
            &packages,
            &overrides,
        )
        .map_err(|err| BaselineError::Failed(err.to_string()))
    }

    pub(super) fn promote_validated_result(
        &mut self,
        mut promotion: Promotion<'_, G::Snapshot>,
    ) -> Result<RunReport> {
        check_interrupted().map_err(|_| TransactionError::Interrupted)?;
        let repo = self.repo;
        workspace::check_repo_lock_paths(repo, &promotion.config.lock_file)?;
        let flake_path = repo.root().join("flake.lock");
        let current_flake = self.read_required(&flake_path)?;
        let nfu_lock_path = repo.root().join(&promotion.config.lock_file);
        let current_nfu_lock = repo.read_file(&nfu_lock_path)?;
        let pair_plan = plan_candidate_lock_pair(CandidateLockPairInput {
            current_flake: &current_flake,
            candidate_flake: promotion.candidate_bytes,
            current_nfu_bytes: current_nfu_lock.as_deref(),
            old_nfu_lock: promotion.old_nfu_lock,
            old_overrides: promotion.old_overrides,
            selected_overrides: &promotion.eval.selected_overrides,
            target_name: &promotion.target.name,
            multi_target: promotion.config.is_multi_target(),
        })?;
        let flake_lock_changed = pair_plan.flake_lock_changed;
        let nfu_lock_changed = pair_plan.nfu_lock_changed;
        let new_nfu_bytes = pair_plan.new_nfu_bytes;

        let primary_locked = promotion
            .candidate_lock
            .root_input_locked(&promotion.eval.policy.inputs.primary)?;

        let history_record = build_history_record(
            &promotion.target.name,
            None,
            &promotion.eval.policy.inputs.primary,
            primary_locked,
            promotion.candidate_lock,
            &promotion.eval.packages,
            &promotion.eval.selected_overrides,
        )?;
        let prepared_history = self.history.prepare_append()?;

        // Check the snapshot after reads and Git queries, just before the first mutation.
        let outcome = write_lock_pair(
            repo,
            Some(promotion.snapshot),
            &promotion.config.lock_file,
            flake_lock_changed.then_some(promotion.candidate_bytes),
            nfu_lock_changed.then_some(new_nfu_bytes.as_str()),
        )?;

        if let Err(commit_error) = self
            .history
            .commit_append(prepared_history, &history_record)
        {
            let mut written_paths = Vec::with_capacity(2);
            if outcome.flake_written {
                written_paths.push("flake.lock");
            }
            if outcome.nfu_written {
                written_paths.push(promotion.config.lock_file.as_str());
            }
            if written_paths.is_empty() {
                return Err(TransactionError::History(commit_error.into()));
            }
            let written = written_paths.join(" and ");
            let message = match commit_error {
                HistoryCommitError::Serialize(err) => {
                    format!(
                        "updated {written} in the working tree, but failed to serialize history: {err}"
                    )
                }
                HistoryCommitError::Write {
                    write_error,
                    rollback_error: None,
                    ..
                } => {
                    format!(
                        "updated {written} in the working tree, but failed to write history ({write_error}); history was not recorded, so run `nfu retry` to record this approval"
                    )
                }
                HistoryCommitError::Write {
                    write_error,
                    rollback_error: Some(rollback_err),
                    ..
                } => {
                    format!(
                        "updated {written} in the working tree, but failed to write history ({write_error}) and failed to truncate partial write ({rollback_err}); inspect history before running `nfu retry`"
                    )
                }
                HistoryCommitError::Sync(sync_error) => {
                    format!(
                        "updated {written} in the working tree, and wrote the history record to OS buffers, but fsync failed ({sync_error}); durability is unconfirmed—check `nfu status` before re-running `nfu retry`"
                    )
                }
            };
            return Err(TransactionError::Failure(message));
        }
        self.diagnostics.clear();

        append_empty_packages_warning(promotion.eval, &mut promotion.notes);
        let promoted = outcome.flake_written || outcome.nfu_written;
        if promoted {
            promotion.notes.push(
                "Updated lockfiles in working tree; review with git diff and commit when ready."
                    .to_string(),
            );
        } else {
            promotion
                .notes
                .push("No lock or override changes to write.".to_string());
        }

        Ok(RunReport {
            action: promotion.action,
            target: promotion.target.name.clone(),
            input_diffs: promotion.input_diffs,
            transitions: diff_transitions_with_evidence(
                promotion.old_overrides,
                &promotion.eval.selected_overrides,
                promotion.eval.removal_evidence(),
            ),
            active_overrides: promotion.eval.selected_overrides.clone(),
            flake_lock_changed,
            nfu_lock_changed,
            promoted,
            notes: promotion.notes,
        })
    }
}

pub(super) fn build_history_record(
    target: &str,
    commit: Option<String>,
    primary_input: &str,
    primary_locked: LockedSource,
    flake_lock: &FlakeLock,
    packages: &[ManagedPackage],
    overrides: &BTreeMap<String, OverrideEntry>,
) -> Result<ApprovedBuildRecord> {
    let mut pkg_map = BTreeMap::new();
    for p in packages {
        let (source, input, locked) = match overrides.get(&p.attr).map(|ov| &ov.source) {
            None if !p.eval_ok => continue,
            None => (PackageSource::Primary, primary_input, None),
            Some(OverrideSource::Input { input }) => (
                PackageSource::Input,
                input.as_str(),
                Some(flake_lock.root_input_locked(input)?),
            ),
            Some(OverrideSource::Release { locked }) => {
                (PackageSource::Release, primary_input, Some(locked.clone()))
            }
            Some(OverrideSource::LastKnownGood { locked, .. }) => (
                PackageSource::LastKnownGood,
                primary_input,
                Some(locked.clone()),
            ),
        };
        let entry = PackageHistoryEntry {
            rev: if source == PackageSource::Primary {
                primary_locked.rev()
            } else {
                locked.as_ref().and_then(LockedSource::rev)
            }
            .map(str::to_owned),
            locked,
            source,
            version: p.version.clone(),
            input: Some(input.to_string()),
        };
        pkg_map.insert(p.attr.clone(), entry);
    }
    Ok(ApprovedBuildRecord {
        schema_version: 1,
        validated_at: now_utc_iso8601(),
        target: target.to_string(),
        commit,
        primary_input: primary_input.to_string(),
        primary_locked,
        packages: pkg_map,
    })
}
