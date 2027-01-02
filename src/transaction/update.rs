use std::collections::BTreeMap;
use std::time::Instant;

use crate::lockfile::{
    FlakeLock, NFU_LOCK_FILE, NfuLock, OverrideEntry, OverrideTransition,
    diff_transitions_with_evidence,
};
use crate::policy::{EffectivePolicy, ManagedPackage, RepoConfig, TargetConfig};
use crate::resolution::{CandidateEvalResult, verify_combined_binaries};
use crate::shared::signal::check_interrupted;

use super::plan::{
    PreparedUpdate, PreviewFingerprint, SavedPreview, SavedRuns, UpdateCache,
    UpdateCacheFingerprint,
};
use super::promote::{
    CandidateLockPairInput, Selection, plan_candidate_lock_pair, write_lock_pair,
};
use super::workspace::{GitWorkspacePort, WorktreeHandle};
use super::{
    Candidate, CheckoutLocks, Result, RunAction, RunPhase, RunReport, TargetReport,
    TransactionDeps, TransactionError, UpdateOptions, append_empty_packages_warning,
    compute_input_diffs, validate_update_inputs,
};

/// What a run starts from, the same for every target.
struct UpdateRun<'a, W> {
    wt: &'a W,
    base_head: &'a str,
    base_locks: &'a CheckoutLocks,
    opts: &'a UpdateOptions,
    source: String,
    nix_settings: String,
}

impl<W> UpdateRun<'_, W> {
    /// How a failure that no target caused names the run.
    fn name(&self) -> &str {
        self.opts.target.as_deref().unwrap_or("all")
    }
}

/// The pins to check, next to the overrides that were chosen for the old ones.
struct Pins {
    flake_lock: String,
    parsed: FlakeLock,
    old_nfu_lock: NfuLock,
}

/// What the worktree has before its configuration is read.
enum Start {
    /// A saved preview whose pins are in the worktree.
    Preview(PreparedUpdate),
    /// Fresh pins that still have to be resolved.
    Pins(Pins),
}

/// One target, resolved and checked.
struct CheckedTarget {
    name: String,
    selected: BTreeMap<String, OverrideEntry>,
    transitions: Vec<OverrideTransition>,
    planned_local_builds: Vec<String>,
    notes: Vec<String>,
    policy: EffectivePolicy,
    packages: Vec<ManagedPackage>,
}

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn update(&self, opts: &UpdateOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        self.refuse_nfu_toml()?;
        validate_update_inputs(&opts.inputs)?;

        let snapshot = repo.capture_snapshot()?;
        let base_head = repo.snapshot_head(&snapshot);
        let locks = CheckoutLocks::read_snapshot(repo, &snapshot)?;
        if opts.locked && locks.flake.is_none() {
            return Err(TransactionError::failure(
                "flake.lock is missing; run nfu update to prepare the initial lock pair",
            ));
        }
        repo.verify_snapshot(&snapshot)?;
        locks.parse_nfu(&repo.root().join(NFU_LOCK_FILE))?;

        let saved = SavedRuns { repo };
        let (preview, mut note) = if opts.dry_run {
            (None, None)
        } else {
            saved.preview()?
        };
        // Read before the worktree copies it, to notice a later edit.
        let flake_nix = self.read_flake_nix()?;
        let wt = self.prepare_working_tree_worktree(base_head, &locks)?;
        self.verbose(format!("worktree: {}", wt.path().display()));
        let run = UpdateRun {
            wt: &wt,
            base_head,
            base_locks: &locks,
            opts,
            source: wt.tracked_tree_fingerprint()?,
            nix_settings: self.nix.settings_fingerprint(wt.path()).map_err(|err| {
                self.map_nix_failure(
                    "update",
                    opts.target.as_deref().unwrap_or("all"),
                    "could not fingerprint Nix settings",
                    &err,
                )
            })?,
        };

        let mut reused = None;
        if let Some(preview) = preview {
            let changed = preview
                .fingerprint
                .changed_categories(&self.preview_fingerprint(&run)?);
            if changed.is_empty() {
                reused = Some(preview.candidate);
            } else {
                note = Some(format!(
                    "Saved preview invalidated: {}.",
                    changed.join(", ")
                ));
            }
        }
        if let Some(note) = &note {
            self.verbose(note);
        }

        // The pins come first: without a current flake.lock, Nix does not
        // evaluate the outputs.
        let start = match reused {
            Some(candidate) => {
                self.repo
                    .write_file(&wt.path().join("flake.lock"), &candidate.flake_lock)?;
                wt.ensure_tracked_in_worktree("flake.lock")?;
                Start::Preview(candidate)
            }
            None => Start::Pins(self.refresh_pins(&run)?),
        };
        let prefix = if opts.locked {
            "could not read the `nfu` output of flake.nix with existing pins (run nfu update if the input graph changed)"
        } else {
            "could not read the `nfu` output of flake.nix"
        };
        let config = self.load_config(wt.path(), "update", run.name(), prefix)?;
        // Without --target, every configured target is resolved.
        let targets: Vec<&TargetConfig> = match opts.target.as_deref() {
            Some(name) => vec![config.select_target(Some(name))?],
            None => config.targets.values().collect(),
        };
        let mut candidate = match start {
            Start::Pins(pins) => self.prepare_candidate(&run, &config, &targets, pins, &saved)?,
            Start::Preview(mut candidate) => {
                self.verbose("Reusing the saved preview.");
                candidate.report.preview_reused = true;
                candidate
            }
        };
        candidate.report.notes.extend(note);
        self.clear();

        if opts.dry_run {
            check_interrupted().map_err(|_| TransactionError::Interrupted)?;
            repo.verify_snapshot(&snapshot)?;
            let preview = SavedPreview::new(self.preview_fingerprint(&run)?, candidate);
            saved.save_preview(&preview)?;
            self.diagnostics.clear();
            return Ok(preview.candidate.report);
        }

        // The policy that chose these overrides must still be the one on disk.
        if self.read_flake_nix()? != flake_nix {
            return Err(TransactionError::failure(
                "flake.nix changed concurrently; aborting transaction",
            ));
        }
        let outcome = write_lock_pair(
            repo,
            &snapshot,
            &candidate.flake_lock,
            Some(&candidate.nfu_lock),
        )?;
        // A completed update consumes or supersedes any saved candidate.
        saved.discard_preview();
        saved.save_checks(&config, &targets, candidate.update_caches);

        self.diagnostics.clear();
        let report = &mut candidate.report;
        report.phase = RunPhase::Prepared;
        report
            .notes
            .push(if outcome.flake_written || outcome.nfu_written {
                "Candidate locks are ready to review with git diff and validate with nfu build."
                    .into()
            } else {
                "The current lock pair matches the prepared candidate.".into()
            });
        Ok(candidate.report)
    }

    /// The bytes of flake.nix in the checkout, when it is a regular file.
    fn read_flake_nix(&self) -> Result<Option<Vec<u8>>> {
        let path = self.repo.root().join("flake.nix");
        if !self.repo.file_exists(&path) {
            return Ok(None);
        }
        Ok(self.repo.read_file_bytes(&path)?)
    }

    fn preview_fingerprint(&self, run: &UpdateRun<'_, G::Worktree>) -> Result<PreviewFingerprint> {
        let mut inputs = run.opts.inputs.clone();
        inputs.sort();
        inputs.dedup();
        Ok(PreviewFingerprint {
            head: run.base_head.to_owned(),
            flake_lock: run.base_locks.flake.as_deref().map(digest),
            override_lock: run.base_locks.nfu.as_deref().map(digest),
            source: run.source.clone(),
            target: run.opts.target.clone(),
            inputs,
            locked: run.opts.locked,
            history: self.history.fingerprint()?,
            nix_settings: run.nix_settings.clone(),
        })
    }

    /// A target's cached checks depend on its own overrides, not on the rest of
    /// the lock.
    fn check_fingerprint(
        &self,
        run: &UpdateRun<'_, G::Worktree>,
        pins: &Pins,
        target: &str,
        overrides: &BTreeMap<String, OverrideEntry>,
    ) -> Result<UpdateCacheFingerprint> {
        Ok(UpdateCacheFingerprint {
            flake_lock: digest(&pins.flake_lock),
            override_lock: digest(&serde_json::to_string(overrides)?),
            source_tree: run.source.clone(),
            target: target.to_owned(),
            nix_settings: run.nix_settings.clone(),
            nfu_build: self.nix.discovery_fingerprint(),
        })
    }

    /// Resolves every target against the refreshed inputs and combines the
    /// results into one pair. Any failure leaves nothing behind.
    fn prepare_candidate(
        &self,
        run: &UpdateRun<'_, G::Worktree>,
        config: &RepoConfig,
        targets: &[&TargetConfig],
        pins: Pins,
        saved: &SavedRuns<'_, G>,
    ) -> Result<PreparedUpdate> {
        let old_flake = run
            .base_locks
            .parse_flake(&self.repo.root().join("flake.lock"))?
            .unwrap_or_else(FlakeLock::empty);
        for target in targets {
            pins.old_nfu_lock.validate_paths(&target.name)?;
        }

        let unchanged_pins = !run.opts.locked
            && !run.opts.dry_run
            && run.base_locks.flake.as_deref() == Some(pins.flake_lock.as_str())
            && run.base_locks.nfu.is_some();
        let checks = if unchanged_pins {
            saved.checks()?
        } else {
            BTreeMap::new()
        };
        let mut checked = Vec::with_capacity(targets.len());
        for target in targets {
            let result = self.check_target(run, &pins, target, checks.get(&target.name));
            checked.push(result.map_err(|error| {
                if targets.len() == 1 || matches!(error, TransactionError::Interrupted) {
                    error
                } else {
                    error.reworded(format!("target '{}': {}", target.name, error.message()))
                }
            })?);
        }
        self.build_prepared_update(run, config, &old_flake, pins, checked)
    }

    /// Refreshes the inputs of the worktree, once for the run.
    fn refresh_pins(&self, run: &UpdateRun<'_, G::Worktree>) -> Result<Pins> {
        let old_nfu_lock = run
            .base_locks
            .parse_nfu(&self.repo.root().join(NFU_LOCK_FILE))?;
        if run.opts.locked {
            self.verbose("Using the existing flake pins.");
        } else {
            self.report_progress("Resolving flake inputs in the isolated worktree...");
            let start = Instant::now();
            let update = self.nix.flake_update(run.wt.path(), &run.opts.inputs);
            self.verbose(format!(
                "Input resolution took {:.3}s.",
                start.elapsed().as_secs_f64()
            ));
            update.map_err(|err| {
                self.map_nix_failure("update", run.name(), "nix flake update failed", &err)
            })?;
        }

        let path = run.wt.path().join("flake.lock");
        let flake_lock = match self.repo.read_file(&path)? {
            Some(raw) => raw,
            None => {
                // Nix omits flake.lock for an inputless flake. Store the empty graph
                // so preparation and approval still identify a pair of files.
                let empty = FlakeLock::empty().to_pretty_string()?;
                self.repo.write_file(&path, &empty)?;
                empty
            }
        };
        run.wt.ensure_tracked_in_worktree("flake.lock")?;
        let parsed = flake_lock
            .parse::<FlakeLock>()
            .map_err(|source| TransactionError::LockfileFile { path, source })?;
        Ok(Pins {
            flake_lock,
            parsed,
            old_nfu_lock,
        })
    }

    /// Chooses the overrides of one target and checks the target with them,
    /// reusing what a previous update found when nothing changed for it.
    fn check_target(
        &self,
        run: &UpdateRun<'_, G::Worktree>,
        pins: &Pins,
        target: &TargetConfig,
        saved: Option<&UpdateCache>,
    ) -> Result<CheckedTarget> {
        let old_overrides = pins.old_nfu_lock.effective_overrides(&target.name);
        let candidate = Candidate {
            target,
            flake_lock: &pins.parsed,
            base_head: run.base_head,
            base_locks: run.base_locks,
        };
        let current = self.check_fingerprint(run, pins, &target.name, &old_overrides)?;
        let start = Instant::now();
        let Some(saved) = saved.filter(|saved| saved.fingerprint == current) else {
            let evaluated = self.evaluate_candidate(run.wt, &candidate);
            self.verbose(format!(
                "Fallback resolution took {:.3}s.",
                start.elapsed().as_secs_f64()
            ));
            let eval =
                evaluated.map_err(|diag| self.map_eval_diag("update", &target.name, &diag))?;
            return self.finish_target(run, pins, target, eval, None);
        };

        self.verbose(format!("[{}] {}", target.name, saved.policy.describe()));
        if saved.active_overrides.is_empty() && saved.planned_local_builds.is_empty() {
            self.verbose(
                "Inputs and tracked source unchanged with no active overrides; reusing previous update result.",
            );
            return Ok(CheckedTarget {
                name: target.name.clone(),
                selected: old_overrides,
                transitions: Vec::new(),
                planned_local_builds: Vec::new(),
                notes: saved.notes.clone(),
                policy: saved.policy.clone(),
                packages: saved.packages.clone(),
            });
        }
        let reprobed = self
            .reprobe_cached_overrides(
                run.wt,
                &candidate,
                &saved.policy,
                &saved.packages,
                &saved.active_overrides,
                &saved.planned_local_builds,
            )
            .map_err(|diag| self.map_eval_diag("update", &target.name, &diag))?;
        self.verbose(format!(
            "Targeted fallback re-probe took {:.3}s.",
            start.elapsed().as_secs_f64()
        ));
        self.finish_target(
            run,
            pins,
            target,
            reprobed.eval,
            Some(reprobed.selections_changed),
        )
    }

    /// The end of both paths of `check_target`: writes the target's pair to the
    /// worktree, checks the target with it, and describes the result.
    fn finish_target(
        &self,
        run: &UpdateRun<'_, G::Worktree>,
        pins: &Pins,
        target: &TargetConfig,
        eval: CandidateEvalResult,
        // Set on the fast path: whether the re-probe changed a selection.
        reprobed_changes: Option<bool>,
    ) -> Result<CheckedTarget> {
        let wt = run.wt;
        let old_overrides = pins.old_nfu_lock.effective_overrides(&target.name);
        let pair = plan_candidate_lock_pair(CandidateLockPairInput {
            current_flake: run.base_locks.flake.as_deref(),
            candidate_flake: &pins.flake_lock,
            current_nfu_bytes: run.base_locks.nfu.as_deref(),
            old_nfu_lock: &pins.old_nfu_lock,
            selected: &BTreeMap::from([(
                target.name.as_str(),
                Selection {
                    primary: &eval.policy.inputs.primary,
                    overrides: &eval.selected_overrides,
                },
            )]),
            drop_other_targets: false,
        })?;

        // The cached result was checked with an unchanged pair.
        if reprobed_changes.is_none_or(|changed| changed || pair.nfu_lock_changed) {
            let nfu_path = wt.path().join(NFU_LOCK_FILE);
            if self.repo.read_file(&nfu_path)?.as_deref() != Some(&pair.new_nfu_bytes) {
                self.repo.write_file(&nfu_path, &pair.new_nfu_bytes)?;
            }
            wt.ensure_tracked_in_worktree(NFU_LOCK_FILE)?;
            self.nix
                .dry_run_installables(wt.path(), &[target.build_installable()])
                .map_err(|err| {
                    let prefix = if run.opts.locked {
                        "could not evaluate the target with existing pins (run nfu update if the input graph changed)"
                    } else {
                        "could not evaluate the prepared target"
                    };
                    self.map_nix_failure("update", &target.name, prefix, &err)
                })?;
            verify_combined_binaries(self.nix, wt.path(), target, &eval)
                .map_err(|diag| self.map_eval_diag("update", &target.name, &diag))?;
        } else {
            self.verbose("Active overrides unchanged; skipping full target dry-run.");
        }

        let mut notes = eval.notes.clone();
        append_empty_packages_warning(&target.name, &eval, &mut notes);
        let transitions = diff_transitions_with_evidence(
            &old_overrides,
            &eval.selected_overrides,
            eval.removal_evidence(),
        );
        Ok(CheckedTarget {
            name: target.name.clone(),
            transitions,
            selected: eval.selected_overrides,
            planned_local_builds: eval.planned_local_builds,
            notes,
            policy: eval.policy,
            packages: eval.packages,
        })
    }

    fn build_prepared_update(
        &self,
        run: &UpdateRun<'_, G::Worktree>,
        config: &RepoConfig,
        old_flake: &FlakeLock,
        pins: Pins,
        checked: Vec<CheckedTarget>,
    ) -> Result<PreparedUpdate> {
        let selected = checked
            .iter()
            .map(|target| {
                let selection = Selection {
                    primary: &target.policy.inputs.primary,
                    overrides: &target.selected,
                };
                (target.name.as_str(), selection)
            })
            .collect();
        let pair = plan_candidate_lock_pair(CandidateLockPairInput {
            current_flake: run.base_locks.flake.as_deref(),
            candidate_flake: &pins.flake_lock,
            current_nfu_bytes: run.base_locks.nfu.as_deref(),
            old_nfu_lock: &pins.old_nfu_lock,
            selected: &selected,
            drop_other_targets: run.opts.target.is_none(),
        })?;
        drop(selected);
        let lock = pair.new_nfu_bytes.parse::<NfuLock>()?;

        let mut notes = Vec::new();
        let unchecked: Vec<&str> = config
            .targets
            .keys()
            .map(String::as_str)
            .filter(|name| checked.iter().all(|target| target.name != *name))
            .collect();
        if pair.flake_lock_changed && !unchecked.is_empty() {
            notes.push(format!(
                "flake.lock changed, and these targets were not rechecked: {}. Run `nfu update` without --target to recheck them.",
                unchecked.join(", ")
            ));
        }

        let mut targets = BTreeMap::new();
        let mut update_caches = BTreeMap::new();
        for target in checked {
            let active_overrides = lock.effective_overrides(&target.name);
            if let Some(cache) = UpdateCache::new(
                self.check_fingerprint(run, &pins, &target.name, &active_overrides)?,
                target.policy,
                target.packages,
                active_overrides.clone(),
                target.planned_local_builds.clone(),
                target.notes.clone(),
            ) {
                update_caches.insert(target.name.clone(), cache);
            }
            targets.insert(
                target.name,
                TargetReport {
                    transitions: target.transitions,
                    active_overrides,
                    planned_local_builds: target.planned_local_builds,
                    notes: target.notes,
                },
            );
        }
        let report = RunReport {
            action: RunAction::Update,
            phase: RunPhase::Preview,
            input_diffs: compute_input_diffs(old_flake, &pins.parsed),
            flake_lock_changed: pair.flake_lock_changed,
            nfu_lock_changed: pair.nfu_lock_changed,
            preview_reused: false,
            notes,
            targets,
        };
        Ok(PreparedUpdate {
            flake_lock: pins.flake_lock,
            nfu_lock: pair.new_nfu_bytes,
            report,
            update_caches,
        })
    }
}

fn digest(raw: &str) -> String {
    blake3::hash(raw.as_bytes()).to_hex().to_string()
}
