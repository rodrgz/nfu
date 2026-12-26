use std::str::FromStr;

use crate::lockfile::FlakeLock;
use crate::resolution::{EvalFailureKind, NixFailureKind, run_full_validation};

use super::promote::Promotion;
use super::workspace::{GitWorkspacePort, WorktreeHandle};
use super::{
    Candidate, Result, RetryOptions, RunAction, RunReport, TransactionDeps, TransactionError,
    compute_input_diffs,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn retry(&mut self, opts: &RetryOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;

        self.ensure_flake_lock_present()?;

        let snapshot = repo.capture_snapshot(&config.lock_file)?;
        let base_head = repo.snapshot_head(&snapshot);

        let old_nfu_lock = self.load_nfu_lock(&repo.root().join(&config.lock_file))?;
        let old_overrides = old_nfu_lock.effective_overrides(&target.name);
        let flake_lock_path = repo.root().join("flake.lock");
        let cand_flake_lock_bytes = self.read_required(&flake_lock_path)?;
        let cand_flake_lock = FlakeLock::from_str(&cand_flake_lock_bytes).map_err(|source| {
            TransactionError::LockfileFile {
                path: flake_lock_path,
                source,
            }
        })?;

        let head_flake_lock = repo
            .show_file_at(base_head, "flake.lock")?
            .and_then(|s| FlakeLock::from_str(&s).ok());
        let input_diffs = head_flake_lock
            .as_ref()
            .map(|h| compute_input_diffs(h, &cand_flake_lock))
            .unwrap_or_default();

        // Isolated worktree seeded with HEAD + all current local tracked/staged changes (including locks).
        let wt = self.prepare_working_tree_worktree(base_head, &config.lock_file, opts.verbose)?;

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
            .map_err(|diag| {
                self.clear();
                if diag.kind == EvalFailureKind::Interrupted {
                    return TransactionError::Interrupted;
                }
                let mut msg =
                    self.record_failure_msg("retry", &target.name, &diag.headline, &diag.log);
                msg.push_str(
                    "\n\nWorking directory (flake.lock and all local edits) was left intact.",
                );
                TransactionError::Failure(msg)
            })?;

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
            msg.push_str("\n\nWorking directory (flake.lock and all local edits) was left intact.");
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
            action: RunAction::Retry,
            notes: Vec::new(),
        })
    }
}
