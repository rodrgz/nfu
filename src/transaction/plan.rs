use crate::lockfile::diff_transitions_with_evidence;

use super::promote::{CandidateLockPairInput, plan_candidate_lock_pair};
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
        let current_flake = self.read_required(&repo.root().join("flake.lock"))?;
        let old_flake_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
        let current_nfu_bytes = repo.read_file(&repo.root().join(&config.lock_file))?;
        let old_nfu_lock = self.load_nfu_lock(&repo.root().join(&config.lock_file))?;
        let old_overrides = old_nfu_lock.effective_overrides(&target.name);

        let wt = self.prepare_working_tree_worktree(&base_head, &config.lock_file, opts.verbose)?;

        self.report_progress("Updating flake inputs in isolated worktree...");
        self.nix
            .flake_update(wt.path(), &opts.inputs)
            .map_err(|e| self.map_nix_failure("plan", &target.name, "flake update failed", &e))?;

        let candidate_flake = self.read_required(&wt.path().join("flake.lock"))?;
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

        let transitions = diff_transitions_with_evidence(
            &old_overrides,
            &eval.selected_overrides,
            eval.removal_evidence(),
        );
        let pair_plan = plan_candidate_lock_pair(CandidateLockPairInput {
            current_flake: &current_flake,
            candidate_flake: &candidate_flake,
            current_nfu_bytes: current_nfu_bytes.as_deref(),
            old_nfu_lock: &old_nfu_lock,
            old_overrides: &old_overrides,
            selected_overrides: &eval.selected_overrides,
            target_name: &target.name,
            multi_target: config.is_multi_target(),
        })?;
        let flake_lock_changed = pair_plan.flake_lock_changed;
        let nfu_lock_changed = pair_plan.nfu_lock_changed;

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
