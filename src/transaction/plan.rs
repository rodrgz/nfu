use crate::lockfile::diff_transitions;

use super::*;

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn plan(&mut self, opts: &PlanOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;

        self.ensure_flake_lock_present()?;
        let base_head = repo.head_sha()?;
        let old_flake_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
        let old_nfu_lock = self.load_nfu_lock(&repo.root().join(&config.lock_file))?;
        let old_overrides = old_nfu_lock.effective_overrides(&target.name);

        let wt = repo.create_worktree(&base_head)?;
        // Mirror any uncommitted local tracked changes into the read-only plan worktree
        // so users can preview `nfu plan` even before committing flake/config edits.
        let dirty_files = repo.dirty_tracked_files()?;
        repo.overlay_local_tracked_changes(&wt, &dirty_files)?;

        self.report_progress("Updating flake inputs in isolated worktree...");
        if opts.verbose {
            self.verbose(format!("worktree: {}", wt.path().display()));
        }
        if let Err(e) = self.nix.flake_update(wt.path(), &opts.inputs) {
            self.clear();
            return Err(self.record_failure(
                "plan",
                &target.name,
                &format!("flake update failed: {}", e.summary),
                &e.format_diagnostic(),
            ));
        }

        let cand_flake_lock = self.load_flake_lock(&wt.path().join("flake.lock"))?;
        let input_diffs = compute_input_diffs(&old_flake_lock, &cand_flake_lock);

        let eval = self
            .evaluate_candidate(
                &wt,
                Candidate {
                    config: &config,
                    target,
                    flake_lock: &cand_flake_lock,
                    base_head: &base_head,
                    dry_run_only: true,
                    verbose: opts.verbose,
                },
            )
            .map_err(|diag| {
                self.clear();
                self.record_failure("plan", &target.name, &diag.headline, &diag.log)
            })?;
        self.clear();

        let transitions = diff_transitions(&old_overrides, &eval.selected_overrides);
        let flake_lock_changed = repo.read_file(&repo.root().join("flake.lock"))?
            != repo.read_file(&wt.path().join("flake.lock"))?;
        let nfu_lock_changed =
            !NfuLock::semantic_overrides_eq(&old_overrides, &eval.selected_overrides);

        let mut notes = vec![
            "Dry-run plan only: working directory, locks, and refs were not modified.".to_string(),
        ];
        if !eval.planned_local_builds.is_empty() {
            notes.push(format!(
            "Packages permitted to build locally (skipped during dry-run plan, verified during update): {}",
            eval.planned_local_builds.join(", ")
        ));
        }
        append_empty_packages_warning(&eval, &mut notes);

        Ok(RunReport {
            action: "plan".to_string(),
            target: target.name.clone(),
            input_diffs,
            transitions,
            active_overrides: eval.selected_overrides,
            flake_lock_changed,
            nfu_lock_changed,
            promoted: false,
            committed_sha: None,
            validated_ref_updated: false,
            notes,
        })
    }
}
