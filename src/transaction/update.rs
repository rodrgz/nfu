use std::str::FromStr;

use crate::lockfile::FlakeLock;
use crate::resolution::run_full_validation;

use super::promote::{BaselineError, Promotion};
use super::workspace::{GitWorkspacePort, WorktreeHandle};
use super::{
    Candidate, Result, RunAction, RunReport, TransactionDeps, TransactionError, UpdateOptions,
    compute_input_diffs, short_sha, validate_update_inputs,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn update(&mut self, opts: &UpdateOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;
        validate_update_inputs(&opts.inputs)?;

        self.ensure_flake_lock_present()?;

        let snapshot = repo.capture_snapshot(&config.lock_file)?;
        let base_head = repo.snapshot_head(&snapshot);
        let mut notes = Vec::new();

        // Step 1: On first run (no history yet), confirm current working tree as baseline.
        if self.history.latest_for_target(&target.name)?.is_none() {
            self.report_progress(format!(
                "No validated baseline yet; confirming current configuration ({})...",
                short_sha(base_head)
            ));
            match self.confirm_baseline_build(&config, target, base_head, opts.verbose) {
                Ok(record) => {
                    self.history.append(&record)?;
                    notes.push(
                        "Confirmed initial baseline and recorded package history.".to_string(),
                    );
                }
                Err(BaselineError::Fatal(err)) => {
                    self.clear();
                    return Err(err);
                }
                Err(BaselineError::Network(diag)) => {
                    self.clear();
                    return Err(self.record_failure(
                        "update-bootstrap",
                        &target.name,
                        "network error while confirming initial baseline",
                        &diag,
                    ));
                }
                Err(BaselineError::Failed(reason)) => {
                    notes.push(format!(
                        "Warning: initial baseline validation failed ({reason}); continuing without a last-known-good baseline for this run."
                    ));
                }
            }
        }

        // Step 2: Create isolated worktree with local tracked/staged edits and update inputs.
        let old_flake_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
        let old_nfu_lock = self.load_nfu_lock(&repo.root().join(&config.lock_file))?;
        let old_overrides = old_nfu_lock.effective_overrides(&target.name);

        let wt = self.prepare_working_tree_worktree(base_head, &config.lock_file, opts.verbose)?;
        self.report_progress("Updating flake inputs in isolated worktree...");
        self.nix
            .flake_update(wt.path(), &opts.inputs)
            .map_err(|e| {
                self.map_nix_failure("update", &target.name, "nix flake update failed", &e)
            })?;

        let cand_flake_path = wt.path().join("flake.lock");
        let cand_flake_lock_bytes = self.read_required(&cand_flake_path)?;
        let cand_flake_lock = FlakeLock::from_str(&cand_flake_lock_bytes).map_err(|source| {
            TransactionError::LockfileFile {
                path: cand_flake_path,
                source,
            }
        })?;
        let input_diffs = compute_input_diffs(&old_flake_lock, &cand_flake_lock);

        // Step 3: Reevaluate all overrides from scratch in the isolated worktree.
        let eval = self
            .evaluate_candidate(
                &wt,
                &Candidate {
                    config: &config,
                    target,
                    flake_lock: &cand_flake_lock,
                    base_head,
                    dry_run_only: false,
                    verbose: opts.verbose,
                },
            )
            .map_err(|diag| self.map_eval_diag("update", &target.name, &diag))?;

        // Step 4: Full validation (nix flake check + full target build with --no-link).
        self.report_progress(format!("Running full validation for '{}'...", target.name));
        run_full_validation(
            self.nix,
            wt.path(),
            target,
            eval.policy.build_command.as_deref(),
            opts.verbose,
        )
        .map_err(|e| self.map_nix_failure("update", &target.name, "full validation failed", &e))?;
        self.clear();

        // Step 5: Verify base is intact (TOCTOU) and write candidate locks atomically.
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
            action: RunAction::Update,
            notes,
        })
    }
}
