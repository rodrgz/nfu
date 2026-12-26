use crate::history::{LastKnownGood, PackageHistoryEntry, PackageSource};
use crate::lockfile::{LockedSource, OverrideSource, diff_transitions};
use crate::policy::ManagedPackage;
use crate::resolution::run_full_validation;

use super::*;

pub(super) struct LockPairOutcome {
    pub flake_written: bool,
    pub nfu_written: bool,
}

pub(super) fn write_lock_pair<G: GitWorkspacePort>(
    repo: &G,
    snapshot: Option<&G::Snapshot>,
    lock_file: &str,
    flake_content: Option<&str>,
    nfu_content: Option<&str>,
) -> Result<LockPairOutcome> {
    check_interrupted().map_err(|_| TransactionError::Interrupted)?;
    workspace::check_lock_paths(repo.root(), lock_file)?;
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
        if flake_changed
            && let Some(prev_flake) = cur_flake.as_deref()
            && let Err(restore_error) = repo.write_file(&flake_path, prev_flake)
        {
            return Err(TransactionError::RestoreFlakeLock {
                write_error,
                restore_error,
            });
        }
        return Err(write_error.into());
    }

    Ok(LockPairOutcome {
        flake_written: flake_changed,
        nfu_written: nfu_changed,
    })
}

pub(super) struct BaselineOverlayHistory<'a> {
    pub base: &'a dyn HistoryLedgerPort,
    pub ephemeral: Option<&'a ApprovedBuildRecord>,
}

impl HistoryLedgerPort for BaselineOverlayHistory<'_> {
    fn append(&mut self, _: &ApprovedBuildRecord) -> std::result::Result<(), HistoryError> {
        unreachable!("resolution never appends to history")
    }

    fn last_working_primary(
        &self,
        target: &str,
        primary: &str,
        package: &str,
    ) -> std::result::Result<Option<LastKnownGood>, HistoryError> {
        if let Some(rec) = self.ephemeral
            && rec.target == target
            && rec.primary_input == primary
            && rec
                .packages
                .get(package)
                .is_some_and(|entry| entry.source == PackageSource::Primary)
        {
            return Ok(Some(LastKnownGood {
                locked: rec.primary_locked.clone(),
                approved_commit: rec.commit.clone(),
            }));
        }
        self.base.last_working_primary(target, primary, package)
    }

    fn latest_for_target(
        &self,
        target: &str,
    ) -> std::result::Result<Option<ApprovedBuildRecord>, HistoryError> {
        if let Some(rec) = self.ephemeral
            && rec.target == target
        {
            return Ok(Some(rec.clone()));
        }
        self.base.latest_for_target(target)
    }
}

pub(super) struct Promotion<'a, S> {
    pub config: &'a RepoConfig,
    pub target: &'a TargetConfig,
    pub snapshot: &'a S,
    pub old_nfu_lock: &'a NfuLock,
    pub old_overrides: &'a BTreeMap<String, OverrideEntry>,
    pub candidate_bytes: &'a str,
    pub candidate_lock: &'a FlakeLock,
    pub eval: &'a CandidateEvalResult,
    pub input_diffs: Vec<InputDiff>,
    pub no_commit: bool,
    pub has_unrelated_dirty: bool,
    pub baseline_ref_updated: bool,
    pub action: &'a str,
    pub notes: Vec<String>,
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
        let repo = self.repo;
        let wt = repo.create_worktree(commit).map_err(|err| {
            if err.is_interrupted() {
                BaselineError::Fatal(TransactionError::Interrupted)
            } else {
                BaselineError::Failed(err.to_string())
            }
        })?;
        workspace::check_lock_paths(wt.path(), &config.lock_file)
            .map_err(|e| BaselineError::Failed(e.to_string()))?;
        let flake_lock = self
            .load_flake_lock(&wt.path().join("flake.lock"))
            .map_err(|e| BaselineError::Failed(e.to_string()))?;
        let nfu_lock = self
            .load_nfu_lock(&wt.path().join(&config.lock_file))
            .map_err(|e| BaselineError::Failed(e.to_string()))?;
        let policy = resolve_effective_policy(self.nix, wt.path(), config, target)
            .map_err(BaselineError::nix)?;
        let packages = match discover_packages(self.nix, wt.path(), target, &policy) {
            Ok(packages) => packages,
            Err(err) if err.aborts_resolution() => return Err(BaselineError::nix(err)),
            Err(_) => Vec::new(),
        };

        run_full_validation(
            self.nix,
            wt.path(),
            target,
            policy.build_command.as_deref(),
            verbose,
        )
        .map_err(BaselineError::nix)?;
        let overrides = nfu_lock.effective_overrides(&target.name);
        let primary_locked = flake_lock
            .root_input_locked(&policy.inputs.primary)
            .map_err(|err| BaselineError::Failed(err.to_string()))?;
        Ok(build_history_record(
            &target.name,
            commit,
            &policy.inputs.primary,
            primary_locked,
            &packages,
            &overrides,
        ))
    }

    pub(super) fn persist_baseline(
        &mut self,
        target_name: &str,
        record: &ApprovedBuildRecord,
    ) -> Result<()> {
        self.history.append(record)?;
        self.repo.update_validated_ref(target_name, &record.commit)?;
        Ok(())
    }

    pub(super) fn promote_validated_result(
        &mut self,
        mut promotion: Promotion<'_, G::Snapshot>,
    ) -> Result<RunReport> {
        check_interrupted().map_err(|_| TransactionError::Interrupted)?;
        let repo = self.repo;
        let base_head = repo.snapshot_head(promotion.snapshot);
        workspace::check_lock_paths(repo.root(), &promotion.config.lock_file)?;
        let flake_path = repo.root().join("flake.lock");
        let current_flake = self.read_required(&flake_path)?;
        let flake_lock_changed = current_flake != promotion.candidate_bytes;
        let commit_flake_lock = flake_lock_changed || repo.is_file_dirty("flake.lock")?;
        let overrides_changed = !NfuLock::semantic_overrides_eq(
            promotion.old_overrides,
            &promotion.eval.selected_overrides,
        );

        let nfu_lock_path = repo.root().join(&promotion.config.lock_file);
        let current_nfu_lock = repo.read_file(&nfu_lock_path)?;
        let mut new_nfu_lock = promotion.old_nfu_lock.clone();
        let should_write_nfu_lock = commit_flake_lock
            || overrides_changed
            || current_nfu_lock.is_none()
            || (promotion.config.is_multi_target()
                && !promotion.old_nfu_lock.global_overrides().is_empty());
        if should_write_nfu_lock {
            new_nfu_lock.set_overrides_for_target(
                &promotion.target.name,
                promotion.config.is_multi_target(),
                promotion.eval.selected_overrides.clone(),
            );
        }
        let new_nfu_bytes = new_nfu_lock.to_pretty_string();
        let nfu_lock_changed =
            should_write_nfu_lock && current_nfu_lock.as_deref() != Some(new_nfu_bytes.as_str());
        let commit_nfu_lock = nfu_lock_changed
            || !repo.is_tracked(&promotion.config.lock_file)
            || repo.is_file_dirty(&promotion.config.lock_file)?;

        let mut files_to_commit = Vec::new();
        if commit_flake_lock {
            files_to_commit.push("flake.lock");
        }
        if commit_nfu_lock {
            files_to_commit.push(promotion.config.lock_file.as_str());
        }

        let should_commit =
            !promotion.no_commit && !promotion.has_unrelated_dirty && !files_to_commit.is_empty();
        let should_update_ref = !promotion.no_commit
            && !promotion.has_unrelated_dirty
            && (should_commit
                || repo
                    .get_validated_commit(&promotion.target.name)
                    .as_deref()
                    != Some(base_head));
        let primary_locked = should_update_ref
            .then(|| {
                promotion
                    .candidate_lock
                    .root_input_locked(&promotion.eval.policy.inputs.primary)
            })
            .transpose()?;

        // Check the snapshot after reads and Git queries, just before the first mutation.
        let outcome = write_lock_pair(
            repo,
            Some(promotion.snapshot),
            &promotion.config.lock_file,
            flake_lock_changed.then_some(promotion.candidate_bytes),
            nfu_lock_changed.then_some(new_nfu_bytes.as_str()),
        )?;

        let committed_sha = if should_commit {
            let message = if commit_flake_lock {
                UPDATE_INPUTS_COMMIT_MSG
            } else {
                UPDATE_OVERRIDES_COMMIT_MSG
            };
            Some(repo.stage_and_commit(&files_to_commit, message)?)
        } else {
            None
        };
        if let Some(primary_locked) = primary_locked {
            let commit = committed_sha.as_deref().unwrap_or(base_head);
            self.history.append(&build_history_record(
                &promotion.target.name,
                commit,
                &promotion.eval.policy.inputs.primary,
                primary_locked,
                &promotion.eval.packages,
                &promotion.eval.selected_overrides,
            ))?;
            repo.update_validated_ref(&promotion.target.name, commit)?;
        }

        append_empty_packages_warning(promotion.eval, &mut promotion.notes);
        if promotion.no_commit {
            promotion.notes.push(format!(
                "--no-commit: validated ref ({}) was left unchanged.",
                workspace::validated_ref_name(&promotion.target.name)
            ));
        } else if !promotion.has_unrelated_dirty && !should_commit {
            promotion
                .notes
                .push("No lock or override changes to commit.".to_string());
        }

        Ok(RunReport {
            action: promotion.action.to_string(),
            target: promotion.target.name.clone(),
            input_diffs: promotion.input_diffs,
            transitions: diff_transitions(
                promotion.old_overrides,
                &promotion.eval.selected_overrides,
            ),
            active_overrides: promotion.eval.selected_overrides.clone(),
            flake_lock_changed: commit_flake_lock,
            nfu_lock_changed: commit_nfu_lock,
            promoted: outcome.flake_written || outcome.nfu_written || committed_sha.is_some(),
            committed_sha,
            validated_ref_updated: should_update_ref || promotion.baseline_ref_updated,
            notes: promotion.notes,
        })
    }
}

fn build_history_record(
    target: &str,
    commit: &str,
    primary_input: &str,
    primary_locked: LockedSource,
    packages: &[ManagedPackage],
    overrides: &BTreeMap<String, OverrideEntry>,
) -> ApprovedBuildRecord {
    let mut pkg_map = BTreeMap::new();
    for p in packages {
        let entry = match overrides.get(&p.attr) {
            None => PackageHistoryEntry {
                source: PackageSource::Primary,
                version: p.version.clone(),
                input: Some(primary_input.to_string()),
                rev: primary_locked.rev().map(|s| s.to_string()),
            },
            Some(ov) => match &ov.source {
                OverrideSource::Input { input } => PackageHistoryEntry {
                    source: PackageSource::Input,
                    version: p.version.clone(),
                    input: Some(input.clone()),
                    rev: None,
                },
                OverrideSource::LastKnownGood { locked, .. } => PackageHistoryEntry {
                    source: PackageSource::LastKnownGood,
                    version: p.version.clone(),
                    input: None,
                    rev: locked.rev().map(|s| s.to_string()),
                },
            },
        };
        pkg_map.insert(p.attr.clone(), entry);
    }
    ApprovedBuildRecord {
        schema_version: 1,
        validated_at: now_utc_iso8601(),
        target: target.to_string(),
        commit: commit.to_string(),
        primary_input: primary_input.to_string(),
        primary_locked,
        packages: pkg_map,
    }
}
