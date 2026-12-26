use std::str::FromStr;

use super::*;

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn rollback(&mut self, opts: &RollbackOptions) -> Result<RollbackReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;

        if opts.mode == RollbackMode::ToValidated {
            let sha = repo.get_validated_commit(&target.name).ok_or_else(|| {
                TransactionError::Failure(format!(
                    "no validated commit recorded yet for target '{}' ({})",
                    target.name,
                    workspace::validated_ref_name(&target.name)
                ))
            })?;
            let short = short_sha(&sha);
            let build_attr = target.target_type.build_installable(&target.attr);
            let build_suffix = build_attr.strip_prefix(".#").unwrap_or(&build_attr);
            let cmds = vec![
                format!(
                    "git worktree add --detach /tmp/nfu-recovery-{} {}",
                    short, sha
                ),
                format!(
                    "nix build --no-update-lock-file /tmp/nfu-recovery-{}#{}",
                    short, build_suffix
                ),
            ];
            return Ok(RollbackReport {
                mode: "to-validated".to_string(),
                message: format!(
                    "Last validated commit for '{}': {} (working directory left untouched; run the commands below to build it in a separate worktree, or run `git checkout {} -- flake.lock {}` explicitly).",
                    target.name, sha, sha, config.lock_file
                ),
                committed_sha: None,
                recovery_commands: cmds,
            });
        }

        self.ensure_flake_lock_present()?;
        repo.ensure_index_clean()?;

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

        let mut changed_paths: Vec<String> = Vec::new();

        let commit_msg = match &opts.mode {
            RollbackMode::All => {
                let cur_flake = repo
                    .read_file(&repo.root().join("flake.lock"))?
                    .unwrap_or_default();
                if cur_flake != baseline_flake_raw {
                    repo.write_file(&repo.root().join("flake.lock"), &baseline_flake_raw)?;
                    changed_paths.push("flake.lock".to_string());
                }
                let cur_nfu = repo
                    .read_file(&repo.root().join(&config.lock_file))?
                    .unwrap_or_default();
                if cur_nfu != baseline_nfu_raw {
                    repo.write_file(&repo.root().join(&config.lock_file), &baseline_nfu_raw)?;
                    changed_paths.push(config.lock_file.clone());
                }
                REVERT_ALL_COMMIT_MSG.to_string()
            }
            RollbackMode::Input(input_name) => {
                let cur_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
                let base_lock = FlakeLock::from_str(&baseline_flake_raw)?;
                let restored = cur_lock.restore_input_from(&base_lock, input_name)?;
                let restored_str = restored.to_pretty_string();
                let cur_raw = repo
                    .read_file(&repo.root().join("flake.lock"))?
                    .unwrap_or_default();
                if cur_raw != restored_str {
                    repo.write_file(&repo.root().join("flake.lock"), &restored_str)?;
                    changed_paths.push("flake.lock".to_string());
                }
                // If reverting the primary or stable nixpkgs input, also restore nfu.lock for consistency.
                let affects_overrides = input_name == &config.inputs.primary
                    || config.inputs.stable.as_deref() == Some(input_name.as_str());
                if affects_overrides {
                    let cur_nfu = repo
                        .read_file(&repo.root().join(&config.lock_file))?
                        .unwrap_or_default();
                    if cur_nfu != baseline_nfu_raw {
                        repo.write_file(&repo.root().join(&config.lock_file), &baseline_nfu_raw)?;
                        changed_paths.push(config.lock_file.clone());
                    }
                }
                format!("revert(flake): restore {}", input_name)
            }
            RollbackMode::ToValidated => unreachable!(),
        };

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
            "no recent nfu update commit found to revert (HEAD subject: '{}')",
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
