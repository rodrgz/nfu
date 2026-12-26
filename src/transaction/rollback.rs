use std::str::FromStr;

use super::promote::write_lock_pair;
use super::*;

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn rollback(&mut self, opts: &RollbackOptions) -> Result<RollbackReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;

        if opts.mode == RollbackMode::ToValidated {
            let sha = self.validated_commit(&target.name)?.ok_or_else(|| {
                let name = &target.name;
                let reference = workspace::validated_ref_name(name);
                TransactionError::Failure(format!(
                    "no validated commit recorded yet for target '{name}' ({reference}). Legacy refs require matching target history. Run nfu retry --target {name:?} on a clean checkout to validate this target."
                ))
            })?;
            let short = short_sha(&sha);
            let build_attr = target.target_type.build_installable(&target.attr);
            let build_suffix = build_attr.strip_prefix(".#").unwrap_or(&build_attr);
            let build_target = shell_quote(&format!("/tmp/nfu-recovery-{}#{}", short, build_suffix));
            let cmds = vec![
                format!(
                    "git worktree add --detach /tmp/nfu-recovery-{} {}",
                    short, sha
                ),
                format!("nix build --no-update-lock-file {}", build_target),
            ];
            return Ok(RollbackReport {
                mode: "to-validated".to_string(),
                message: format!(
                    "Last validated commit for '{}': {} (working directory left untouched; run the commands below to build it in a separate worktree, or run `git checkout {} -- flake.lock {}` explicitly).",
                    target.name,
                    sha,
                    sha,
                    shell_quote(&config.lock_file)
                ),
                committed_sha: None,
                recovery_commands: cmds,
            });
        }

        if matches!(opts.mode, RollbackMode::Input(_)) || !repo.is_tracked("flake.lock") {
            self.ensure_flake_lock_present()?;
        }
        repo.ensure_index_clean()?;

        let snapshot = repo.capture_snapshot(&config.lock_file)?;
        let (baseline_is_uncommitted, baseline_ref) =
            latest_update_baseline(repo, &config.lock_file)?;
        let baseline_flake_raw =
            repo.show_file_at(&baseline_ref, "flake.lock")?
                .ok_or_else(|| {
                    TransactionError::Failure(format!("flake.lock not found at {}", baseline_ref))
                })?;
        let baseline_nfu_raw = repo
            .show_file_at(&baseline_ref, &config.lock_file)?
            .unwrap_or_else(|| NfuLock::empty().to_pretty_string());

        let (next_flake, next_nfu, commit_msg): (Option<String>, Option<String>, String) =
            match &opts.mode {
                RollbackMode::All => (
                    Some(baseline_flake_raw),
                    Some(baseline_nfu_raw),
                    REVERT_ALL_COMMIT_MSG.to_string(),
                ),
                RollbackMode::Input(input_name) => {
                    let cur_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
                    let base_lock = FlakeLock::from_str(&baseline_flake_raw).map_err(|e| {
                        TransactionError::Failure(format!("{baseline_ref}:flake.lock: {e}"))
                    })?;
                    let restored = cur_lock.restore_input_from(&base_lock, input_name)?;
                    let restored_str = restored.to_pretty_string();
                    // If reverting the primary/secondary input or any input referenced by overrides,
                    // also restore nfu.lock for consistency.
                    let cur_nfu_refs = match self.load_nfu_lock(&repo.root().join(&config.lock_file))
                    {
                        Ok(lock) => lock.references_input(input_name),
                        Err(_) => true,
                    };
                    let base_nfu_refs = NfuLock::from_str(&baseline_nfu_raw)
                        .map(|lock| lock.references_input(input_name))
                        .unwrap_or(false);
                    let affects_overrides = input_name == &config.inputs.primary
                        || config.inputs.secondary.as_deref() == Some(input_name.as_str())
                        || cur_nfu_refs
                        || base_nfu_refs;
                    (
                        Some(restored_str),
                        affects_overrides.then_some(baseline_nfu_raw),
                        format!("revert(flake): restore {}", input_name),
                    )
                }
                RollbackMode::ToValidated => unreachable!(),
            };

        let outcome = write_lock_pair(
            repo,
            Some(&snapshot),
            &config.lock_file,
            next_flake.as_deref(),
            next_nfu.as_deref(),
        )?;

        let mut changed_paths: Vec<String> = Vec::new();
        if outcome.flake_written {
            changed_paths.push("flake.lock".to_string());
        }
        if outcome.nfu_written {
            changed_paths.push(config.lock_file.clone());
        }

        if changed_paths.is_empty() {
            return Ok(RollbackReport {
                mode: "noop".to_string(),
                message: "No changes to revert.".to_string(),
                committed_sha: None,
                recovery_commands: Vec::new(),
            });
        }

        if baseline_is_uncommitted {
            return Ok(RollbackReport {
                mode: "uncommitted".to_string(),
                message: format!(
                    "Reverted uncommitted changes in {}; no commit created.",
                    changed_paths.join(", ")
                ),
                committed_sha: None,
                recovery_commands: Vec::new(),
            });
        }

        if opts.no_commit {
            return Ok(RollbackReport {
                mode: "no-commit".to_string(),
                message: format!(
                    "Reverted {} in working directory; no commit created (--no-commit).",
                    changed_paths.join(", ")
                ),
                committed_sha: None,
                recovery_commands: Vec::new(),
            });
        }

        let path_refs: Vec<&str> = changed_paths.iter().map(|s| s.as_str()).collect();
        let sha = repo.stage_and_commit(&path_refs, &commit_msg)?;
        Ok(RollbackReport {
            mode: "committed".to_string(),
            message: format!(
                "Reverted {} in commit {} (validated ref preserved).",
                changed_paths.join(", "),
                short_sha(&sha)
            ),
            committed_sha: Some(sha),
            recovery_commands: Vec::new(),
        })
    }
}
fn latest_update_baseline(repo: &impl GitWorkspacePort, lock_file: &str) -> Result<(bool, String)> {
    let flake_dirty = repo.is_file_dirty("flake.lock")?;
    let nfu_dirty = repo.is_file_dirty(lock_file)?;
    if flake_dirty || nfu_dirty {
        return Ok((true, "HEAD".to_string()));
    }

    let subject = repo.commit_subject("HEAD")?;
    if subject != UPDATE_INPUTS_COMMIT_MSG && subject != UPDATE_OVERRIDES_COMMIT_MSG {
        return Err(TransactionError::Failure(format!(
            "no recent nfu update commit found to revert (HEAD subject: '{}'). Run nfu status or use nfu rollback --to-validated for recovery",
            subject
        )));
    }

    let changed = repo.commit_changed_files("HEAD")?;
    if changed.is_empty() || !changed.iter().all(|f| f == "flake.lock" || f == lock_file) {
        return Err(TransactionError::Failure(format!(
            "latest commit modified files outside flake.lock/{}: {}",
            lock_file,
            changed.join(", ")
        )));
    }

    if !repo.rev_exists("HEAD^") {
        return Err(TransactionError::Failure(
            "cannot find parent commit HEAD^ for rollback".to_string(),
        ));
    }
    Ok((false, "HEAD^".to_string()))
}
