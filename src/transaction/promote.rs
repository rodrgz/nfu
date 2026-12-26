use crate::history::{ApprovedBuildRecord, PackageHistoryEntry, PackageSource};
use crate::lockfile::{LockedSource, OverrideSource, diff_transitions};
use crate::policy::ManagedPackage;
use crate::resolution::{NixFailureKind, run_full_validation};

use super::*;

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
    pub(super) fn validate_commit_as_baseline(
        &mut self,
        config: &RepoConfig,
        target: &TargetConfig,
        commit: &str,
        verbose: bool,
    ) -> std::result::Result<(), BaselineError> {
        let repo = self.repo;
        let wt = repo.create_worktree(commit).map_err(|err| {
            if err.is_interrupted() {
                BaselineError::Fatal(err.into())
            } else {
                BaselineError::Failed(err.to_string())
            }
        })?;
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
        self.history
            .append(&build_history_record(
                &target.name,
                commit,
                &policy.inputs.primary,
                primary_locked,
                &packages,
                &overrides,
            ))
            .map_err(|err| BaselineError::Fatal(err.into()))?;
        repo.update_validated_ref(&target.name, commit)
            .map_err(|err| BaselineError::Fatal(err.into()))?;
        Ok(())
    }

    pub(super) fn promote_validated_result(
        &mut self,
        promotion: Promotion<'_, G::Snapshot>,
    ) -> Result<RunReport> {
        let Promotion {
            config,
            target,
            snapshot,
            old_nfu_lock,
            old_overrides,
            candidate_bytes,
            candidate_lock,
            eval,
            input_diffs,
            no_commit,
            has_unrelated_dirty,
            action,
            mut notes,
        } = promotion;

        check_interrupted().map_err(|_| TransactionError::Interrupted)?;
        let repo = self.repo;
        let base_head = repo.snapshot_head(snapshot);
        let flake_path = repo.root().join("flake.lock");
        let current_flake = self.read_required(&flake_path)?;
        let flake_lock_changed = current_flake != candidate_bytes;
        let commit_flake_lock = flake_lock_changed || repo.is_file_dirty("flake.lock")?;
        let overrides_changed =
            !NfuLock::semantic_overrides_eq(old_overrides, &eval.selected_overrides);

        let nfu_lock_path = repo.root().join(&config.lock_file);
        let current_nfu_lock = repo.read_file(&nfu_lock_path)?;
        let mut new_nfu_lock = old_nfu_lock.clone();
        let should_write_nfu_lock = commit_flake_lock
            || overrides_changed
            || current_nfu_lock.is_none()
            || (config.is_multi_target() && !old_nfu_lock.global_overrides().is_empty());
        if should_write_nfu_lock {
            new_nfu_lock.set_overrides_for_target(
                &target.name,
                config.is_multi_target(),
                eval.selected_overrides.clone(),
            );
        }
        let new_nfu_bytes = new_nfu_lock.to_pretty_string();
        let nfu_lock_changed =
            should_write_nfu_lock && current_nfu_lock.as_deref() != Some(new_nfu_bytes.as_str());
        let commit_nfu_lock = nfu_lock_changed
            || !repo.is_tracked(&config.lock_file)
            || repo.is_file_dirty(&config.lock_file)?;

        let mut files_to_commit = Vec::new();
        if commit_flake_lock {
            files_to_commit.push("flake.lock");
        }
        if commit_nfu_lock {
            files_to_commit.push(config.lock_file.as_str());
        }

        let should_commit = !no_commit && !has_unrelated_dirty && !files_to_commit.is_empty();
        let should_update_ref = !no_commit
            && !has_unrelated_dirty
            && (should_commit
                || repo.get_validated_commit(&target.name).as_deref() != Some(base_head));
        let primary_locked = should_update_ref
            .then(|| candidate_lock.root_input_locked(&eval.policy.inputs.primary))
            .transpose()?;

        // Check the snapshot after reads and Git queries, just before the first mutation.
        check_interrupted().map_err(|_| TransactionError::Interrupted)?;
        repo.verify_snapshot(snapshot, &config.lock_file)?;
        if flake_lock_changed {
            repo.write_file(&flake_path, candidate_bytes)?;
        }
        if nfu_lock_changed
            && let Err(write_error) = repo.write_file(&nfu_lock_path, &new_nfu_bytes)
        {
            if flake_lock_changed
                && let Err(restore_error) = repo.write_file(&flake_path, &current_flake)
            {
                return Err(TransactionError::RestoreFlakeLock {
                    write_error,
                    restore_error,
                });
            }
            return Err(write_error.into());
        }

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
                &target.name,
                commit,
                &eval.policy.inputs.primary,
                primary_locked,
                &eval.packages,
                &eval.selected_overrides,
            ))?;
            repo.update_validated_ref(&target.name, commit)?;
        }

        append_empty_packages_warning(eval, &mut notes);
        if no_commit {
            notes.push(format!(
                "--no-commit: validated ref ({}) was left unchanged.",
                workspace::validated_ref_name(&target.name)
            ));
        } else if !has_unrelated_dirty && !should_commit {
            notes.push("No lock or override changes to commit.".to_string());
        }

        Ok(RunReport {
            action: action.to_string(),
            target: target.name.clone(),
            input_diffs,
            transitions: diff_transitions(old_overrides, &eval.selected_overrides),
            active_overrides: eval.selected_overrides.clone(),
            flake_lock_changed: commit_flake_lock,
            nfu_lock_changed: commit_nfu_lock,
            promoted: flake_lock_changed || nfu_lock_changed || committed_sha.is_some(),
            committed_sha,
            validated_ref_updated: should_update_ref,
            notes,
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
