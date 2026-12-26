use std::str::FromStr;

use crate::resolution::run_full_validation;

use super::promote::{BaselineError, Promotion};
use super::*;

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn retry(&mut self, opts: &RetryOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;

        self.ensure_flake_lock_present()?;
        repo.ensure_index_clean()?;

        let snapshot = repo.capture_snapshot(&config.lock_file)?;
        let base_head = repo.snapshot_head(&snapshot);
        let dirty_files = repo.dirty_tracked_files()?;
        let unrelated_dirty: Vec<String> = dirty_files
            .iter()
            .filter(|f| {
                f.as_path() != Path::new("flake.lock")
                    && f.as_path() != Path::new(&config.lock_file)
            })
            .map(|f| f.display().to_string())
            .collect();
        let has_unrelated_dirty = !unrelated_dirty.is_empty();
        let mut notes = Vec::new();
        if has_unrelated_dirty {
            notes.push(format!(
            "Local edits outside flake.lock/{} ({}) were included in validation; auto-commit and validated ref update are skipped.",
            config.lock_file,
            unrelated_dirty.join(", ")
        ));
        }

        let old_nfu_lock = self.load_nfu_lock(&repo.root().join(&config.lock_file))?;
        let old_overrides = old_nfu_lock.effective_overrides(&target.name);
        let flake_lock_path = repo.root().join("flake.lock");
        let cand_flake_lock_bytes = self.read_required(&flake_lock_path)?;
        let cand_flake_lock = FlakeLock::from_str(&cand_flake_lock_bytes).map_err(|e| {
            TransactionError::Failure(format!("{}: {e}", flake_lock_path.display()))
        })?;

        let head_flake_lock = repo
            .show_file_at(base_head, "flake.lock")?
            .and_then(|s| FlakeLock::from_str(&s).ok());
        let input_diffs = head_flake_lock
            .as_ref()
            .map(|h| compute_input_diffs(h, &cand_flake_lock))
            .unwrap_or_default();

        // Isolated worktree seeded with HEAD + all current local tracked modifications (including flake.lock).
        let wt = repo.create_worktree(base_head)?;
        if opts.verbose {
            self.verbose(format!("worktree: {}", wt.path().display()));
        }
        repo.overlay_local_tracked_changes(&wt, &dirty_files)?;
        workspace::check_lock_paths(wt.path(), &config.lock_file)?;
        // Always ensure current flake.lock is copied even if untracked or unchanged.
        repo.write_file(&wt.path().join("flake.lock"), &cand_flake_lock_bytes)?;

        let eval_res = self.evaluate_candidate(
            &wt,
            Candidate {
                config: &config,
                target,
                flake_lock: &cand_flake_lock,
                base_head,
                ephemeral_baseline: None,
                dry_run_only: false,
                verbose: opts.verbose,
            },
        );

        let eval = match eval_res {
            Ok(ev) => ev,
            Err(diag) => {
                self.clear();
                drop(wt);
                if diag.kind == EvalFailureKind::Interrupted {
                    return Err(TransactionError::Interrupted);
                }
                let mut msg =
                    self.record_failure_msg("retry", &target.name, &diag.headline, &diag.log);
                if diag.kind == EvalFailureKind::Other {
                    msg.push_str(&self.retry_recovery_guidance(
                        &config,
                        target,
                        opts.no_commit,
                        opts.verbose,
                    )?);
                }
                return Err(TransactionError::Failure(msg));
            }
        };

        self.report_progress(format!("Running full validation for '{}'...", target.name));
        if let Err(e) = run_full_validation(
            self.nix,
            wt.path(),
            target,
            eval.policy.build_command.as_deref(),
            opts.verbose,
        ) {
            self.clear();
            drop(wt);
            if e.kind == NixFailureKind::Interrupted {
                return Err(TransactionError::Interrupted);
            }
            let mut msg = self.record_failure_msg(
                "retry",
                &target.name,
                &format!("full validation failed: {}", e.summary),
                &e.format_diagnostic(),
            );
            if !e.aborts_resolution() {
                msg.push_str(&self.retry_recovery_guidance(
                    &config,
                    target,
                    opts.no_commit,
                    opts.verbose,
                )?);
            }
            return Err(TransactionError::Failure(msg));
        }
        self.clear();

        self.promote_validated_result(Promotion {
            config: &config,
            target,
            snapshot: &snapshot,
            old_nfu_lock: &old_nfu_lock,
            old_overrides: &old_overrides,
            candidate_bytes: &cand_flake_lock_bytes,
            candidate_lock: &cand_flake_lock,
            eval: &eval,
            input_diffs,
            no_commit: opts.no_commit,
            has_unrelated_dirty,
            baseline_ref_updated: false,
            action: "retry",
            notes,
        })
    }

    fn retry_recovery_guidance(
        &mut self,
        config: &RepoConfig,
        target: &TargetConfig,
        no_commit: bool,
        verbose: bool,
    ) -> Result<String> {
        let repo = self.repo;
        let mut out = String::new();
        out.push_str("\n\nWorking directory (flake.lock and all local edits) was left intact.\n");

        let build_attr = target.target_type.build_installable(&target.attr);
        let build_suffix = build_attr.strip_prefix(".#").unwrap_or(&build_attr);

        if let Some(sha) = self.validated_commit(&target.name)? {
            let short = short_sha(&sha);
            let build_target = shell_quote(&format!("/tmp/nfu-recovery-{}#{}", short, build_suffix));
            out.push_str(&format!(
                "Last validated commit for '{}': {}\nBuild it in a separate worktree without modifying your working directory:\n  git worktree add --detach /tmp/nfu-recovery-{} {}\n  nix build --no-update-lock-file {}\n",
                target.name, sha, short, sha, build_target
            ));
            return Ok(out);
        }

        // No validated ref exists yet: test prior commits in isolated worktrees before offering recovery.
        out.push_str("No validated commit ref recorded yet; testing prior commits for a verified recovery baseline...\n");
        let lock_dirty = repo.is_file_dirty("flake.lock").unwrap_or(false);
        let candidates = repo
            .recent_commits_with_distinct_lock(5)
            .unwrap_or_default();
        let head_sha = repo.head_sha().ok();

        for sha in candidates {
            // If flake.lock wasn't locally edited, HEAD is the commit that just failed.
            if !lock_dirty && head_sha.as_deref() == Some(sha.as_str()) {
                continue;
            }
            match self.confirm_baseline_build(config, target, &sha, verbose) {
                Ok(record) => {
                    let short = short_sha(&sha);
                    let build_target =
                        shell_quote(&format!("/tmp/nfu-recovery-{}#{}", short, build_suffix));
                    if no_commit {
                        out.push_str(&format!(
                            "Verified recovery baseline found at {} (--no-commit: validated ref left unchanged):\n  git worktree add --detach /tmp/nfu-recovery-{} {}\n  nix build --no-update-lock-file {}\n",
                            sha, short, sha, build_target
                        ));
                    } else {
                        match self.persist_baseline(&target.name, &record) {
                            Ok(()) => out.push_str(&format!(
                                "Verified recovery baseline found at {} (recorded in {}):\n  git worktree add --detach /tmp/nfu-recovery-{} {}\n  nix build --no-update-lock-file {}\n",
                                sha,
                                workspace::validated_ref_name(&target.name),
                                short,
                                sha,
                                build_target
                            )),
                            Err(TransactionError::Interrupted) => {
                                return Err(TransactionError::Interrupted);
                            }
                            Err(TransactionError::Workspace(err)) if err.is_interrupted() => {
                                return Err(TransactionError::Interrupted);
                            }
                            Err(_) => return Ok(out),
                        }
                    }
                    return Ok(out);
                }
                Err(BaselineError::Fatal(TransactionError::Interrupted)) => {
                    return Err(TransactionError::Interrupted);
                }
                Err(BaselineError::Fatal(TransactionError::Workspace(err)))
                    if err.is_interrupted() =>
                {
                    return Err(TransactionError::Interrupted);
                }
                Err(BaselineError::Fatal(_)) => return Ok(out),
                Err(_) => {}
            }
        }

        out.push_str(
            "No prior commit within the last 5 distinct locks passed validation automatically.\n",
        );
        Ok(out)
    }
}
