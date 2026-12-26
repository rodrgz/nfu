use crate::lockfile::{NfuLock, diff_transitions};

use super::workspace::{GitWorkspacePort, WorktreeHandle};
use super::{
    Candidate, PlanOptions, Result, RunAction, RunReport, TransactionDeps,
    append_empty_packages_warning, compute_input_diffs, validate_update_inputs,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn plan(&self, opts: &PlanOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;
        validate_update_inputs(&opts.inputs)?;

        self.ensure_flake_lock_present()?;
        let base_head = repo.head_sha()?;
        let old_flake_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
        let old_nfu_lock = self.load_nfu_lock(&repo.root().join(&config.lock_file))?;
        let old_overrides = old_nfu_lock.effective_overrides(&target.name);

        let wt = self.prepare_working_tree_worktree(&base_head, &config.lock_file, opts.verbose)?;

        self.report_progress("Updating flake inputs in isolated worktree...");
        self.nix
            .flake_update(wt.path(), &opts.inputs)
            .map_err(|e| self.map_nix_failure("plan", &target.name, "flake update failed", &e))?;

        let cand_flake_lock = self.load_flake_lock(&wt.path().join("flake.lock"))?;
        let input_diffs = compute_input_diffs(&old_flake_lock, &cand_flake_lock);

        let eval = self
            .evaluate_candidate(
                &wt,
                &Candidate {
                    config: &config,
                    target,
                    flake_lock: &cand_flake_lock,
                    base_head: &base_head,
                    dry_run_only: true,
                    verbose: opts.verbose,
                },
            )
            .map_err(|diag| self.map_eval_diag("plan", &target.name, &diag))?;
        self.clear();

        let transitions = diff_transitions(&old_overrides, &eval.selected_overrides);
        let flake_lock_changed = repo.read_file(&repo.root().join("flake.lock"))?
            != repo.read_file(&wt.path().join("flake.lock"))?;
        let nfu_lock_changed =
            !NfuLock::semantic_overrides_eq(&old_overrides, &eval.selected_overrides);

        let mut notes = vec!["Dry-run plan only: no lockfiles were written.".to_string()];
        if !eval.planned_local_builds.is_empty() {
            notes.push(format!(
                "Packages permitted to build locally (skipped during dry-run plan, verified during update): {}",
                eval.planned_local_builds.join(", ")
            ));
        }
        append_empty_packages_warning(&eval, &mut notes);

        Ok(RunReport {
            action: RunAction::Plan,
            target: target.name.clone(),
            input_diffs,
            transitions,
            active_overrides: eval.selected_overrides,
            flake_lock_changed,
            nfu_lock_changed,
            promoted: false,
            notes,
        })
    }
}
