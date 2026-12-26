use std::str::FromStr;

use crate::resolution::run_full_validation;

use super::promote::{BaselineError, Promotion};
use super::*;

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn update(&mut self, opts: &UpdateOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;
        validate_update_inputs(&opts.inputs)?;

        self.ensure_flake_lock_present()?;
        repo.ensure_index_clean()?;
        if repo.is_file_dirty("flake.lock")? {
            return Err(TransactionError::Failure(
            "flake.lock has uncommitted local modifications; run `nfu retry` to validate it instead"
                .to_string(),
        ));
        }
        if repo.is_file_dirty(&config.lock_file)? {
            return Err(TransactionError::Failure(format!(
                "{} has uncommitted local modifications; commit, revert, or run `nfu retry`",
                config.lock_file
            )));
        }

        let snapshot = repo.capture_snapshot(&config.lock_file)?;
        let base_head = repo.snapshot_head(&snapshot);
        let mut notes = Vec::new();

        let dirty_other: Vec<String> = repo
            .dirty_tracked_files()?
            .into_iter()
            .filter(|f| {
                f.as_path() != Path::new("flake.lock")
                    && f.as_path() != Path::new(&config.lock_file)
            })
            .map(|f| f.display().to_string())
            .collect();
        if !dirty_other.is_empty() {
            notes.push(format!(
            "Uncommitted edits outside flake.lock/{} ({}) were left untouched; validation covers clean HEAD + candidate locks.",
            config.lock_file,
            dirty_other.join(", ")
        ));
        }

        // Step 1: On first run (no validated ref yet), confirm HEAD baseline with a build.
        let mut ephemeral_baseline = None;
        let mut baseline_ref_updated = false;
        if self.validated_commit(&target.name)?.is_none() {
            self.report_progress(format!(
                "No validated baseline yet; confirming current HEAD ({})...",
                short_sha(base_head)
            ));
            match self.confirm_baseline_build(&config, target, base_head, opts.verbose) {
                Ok(record) => {
                    if opts.no_commit {
                        ephemeral_baseline = Some(record);
                        notes.push(format!(
                            "Confirmed initial baseline at {} in memory (--no-commit: validated ref and history were left unchanged).",
                            short_sha(base_head),
                        ));
                    } else {
                        self.persist_baseline(&target.name, &record)?;
                        baseline_ref_updated = true;
                        notes.push(format!(
                            "Confirmed initial validated baseline at {} ({}).",
                            short_sha(base_head),
                            workspace::validated_ref_name(&target.name)
                        ));
                    }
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
                        "Warning: current HEAD ({}) failed initial baseline validation ({}); continuing without a last-known-good baseline for this run.",
                        short_sha(base_head),
                        reason
                    ));
                }
            }
        }

        // Step 2: Create isolated worktree and generate candidate flake.lock.
        let old_flake_lock = self.load_flake_lock(&repo.root().join("flake.lock"))?;
        let old_nfu_lock = self.load_nfu_lock(&repo.root().join(&config.lock_file))?;
        let old_overrides = old_nfu_lock.effective_overrides(&target.name);

        let wt = repo.create_worktree(base_head)?;
        workspace::check_worktree_lock_paths(&wt, &config.lock_file)?;
        if opts.verbose {
            self.verbose(format!("worktree: {}", wt.path().display()));
        }
        self.report_progress("Updating flake inputs in isolated worktree...");
        self.nix
            .flake_update(wt.path(), &opts.inputs)
            .map_err(|e| {
                self.map_nix_failure("update", &target.name, "nix flake update failed", e)
            })?;

        let cand_flake_path = wt.path().join("flake.lock");
        let cand_flake_lock_bytes = self.read_required(&cand_flake_path)?;
        let cand_flake_lock = FlakeLock::from_str(&cand_flake_lock_bytes).map_err(|e| {
            TransactionError::Failure(format!("{}: {e}", cand_flake_path.display()))
        })?;
        let input_diffs = compute_input_diffs(&old_flake_lock, &cand_flake_lock);

        // Step 3: Reevaluate all overrides from scratch in the isolated worktree.
        let eval = self
            .evaluate_candidate(
                &wt,
                Candidate {
                    config: &config,
                    target,
                    flake_lock: &cand_flake_lock,
                    base_head,
                    ephemeral_baseline: ephemeral_baseline.as_ref(),
                    dry_run_only: false,
                    verbose: opts.verbose,
                },
            )
            .map_err(|diag| self.map_eval_diag("update", &target.name, diag))?;

        // Step 4: Full validation (nix flake check + full target build with --no-link).
        self.report_progress(format!("Running full validation for '{}'...", target.name));
        run_full_validation(
            self.nix,
            wt.path(),
            target,
            eval.policy.build_command.as_deref(),
            opts.verbose,
        )
        .map_err(|e| self.map_nix_failure("update", &target.name, "full validation failed", e))?;
        self.clear();

        // Step 5: Verify base is intact (TOCTOU) and promote atomically.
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
            has_unrelated_dirty: false,
            baseline_ref_updated,
            action: "update",
            notes,
        })
    }
}
