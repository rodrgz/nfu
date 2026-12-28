use std::time::Instant;

use crate::lockfile::{FlakeLock, NfuLock, diff_transitions_with_evidence};
use crate::nix::discovery_fingerprint;
use crate::policy::{RepoConfig, TargetConfig};
use crate::shared::signal::check_interrupted;

use super::plan::{
    PreparedUpdate, PreviewFingerprint, SavedPreview, UpdateCache, UpdateCacheFingerprint,
};
use super::promote::{CandidateLockPairInput, plan_candidate_lock_pair, write_lock_pair};
use super::workspace::{GitWorkspacePort, WorktreeHandle};
use super::{
    Candidate, CheckoutLocks, Result, RunAction, RunPhase, RunReport, TransactionDeps,
    TransactionError, UpdateOptions, append_empty_packages_warning, compute_input_diffs,
    validate_update_inputs,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn update(&self, opts: &UpdateOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let (config, raw_config) = self.read_config()?;
        let target = config.select_target(opts.target.as_deref())?;
        validate_update_inputs(&opts.inputs)?;

        let snapshot = repo.capture_snapshot(&config.lock_file)?;
        let base_head = repo.snapshot_head(&snapshot);
        let locks = CheckoutLocks::read_snapshot(repo, &snapshot, &config.lock_file)?;
        if opts.locked && locks.flake.is_none() {
            return Err(TransactionError::Failure(
                "flake.lock is missing; run nfu update to prepare the initial lock pair".into(),
            ));
        }
        repo.verify_snapshot(&snapshot, &config.lock_file)?;

        let preview_path = repo.preview_path();
        let (saved, mut note) = if opts.dry_run {
            (None, None)
        } else {
            match repo.read_file(&preview_path) {
                Ok(None) => (None, None),
                Ok(Some(raw)) => match SavedPreview::parse(&raw) {
                    Some(preview) => (Some(preview), None),
                    None => (
                        None,
                        Some("Saved preview is unreadable; preparing a new candidate.".to_string()),
                    ),
                },
                Err(err) if err.is_interrupted() => return Err(TransactionError::Interrupted),
                Err(_) => (
                    None,
                    Some("Saved preview is unreadable; preparing a new candidate.".to_string()),
                ),
            }
        };
        let wt =
            self.prepare_working_tree_worktree(base_head, &config.lock_file, &locks, opts.verbose)?;

        let fingerprint = if opts.dry_run || saved.is_some() {
            let mut inputs = opts.inputs.clone();
            inputs.sort();
            inputs.dedup();
            Some(PreviewFingerprint {
                head: base_head.to_owned(),
                flake_lock: locks.flake.as_deref().map(digest),
                override_lock: locks.nfu.as_deref().map(digest),
                source: wt.source_fingerprint(&config.lock_file)?,
                configuration: digest(&raw_config),
                target: target.name.clone(),
                inputs,
                locked: opts.locked,
                history: self.history.fingerprint()?,
                nix_settings: self.nix.settings_fingerprint(wt.path()).map_err(|err| {
                    self.map_nix_failure(
                        "update",
                        &target.name,
                        "could not fingerprint Nix settings",
                        &err,
                    )
                })?,
            })
        } else {
            None
        };

        let reused = saved.and_then(|preview| {
            let changed = preview
                .fingerprint
                .changed_categories(fingerprint.as_ref()?);
            if changed.is_empty() {
                return Some(preview.candidate);
            }
            note = Some(format!(
                "Saved preview invalidated: {}.",
                changed.join(", ")
            ));
            None
        });
        if opts.verbose
            && let Some(note) = &note
        {
            self.verbose(note);
        }
        let mut candidate = match reused {
            Some(mut candidate) => {
                if opts.verbose {
                    self.verbose("Reusing the saved preview.");
                }
                candidate.report.preview_reused = true;
                candidate
            }
            None => {
                self.prepare_candidate(&wt, &config, &raw_config, target, base_head, &locks, opts)?
            }
        };
        candidate.report.notes.extend(note);
        self.clear();

        if let Some(fingerprint) = fingerprint.filter(|_| opts.dry_run) {
            check_interrupted().map_err(|_| TransactionError::Interrupted)?;
            repo.verify_snapshot(&snapshot, &config.lock_file)?;
            let preview = SavedPreview::new(fingerprint, candidate);
            repo.write_file(&preview_path, &serde_json::to_string(&preview)?)?;
            self.diagnostics.clear();
            return Ok(preview.candidate.report);
        }

        let outcome = write_lock_pair(
            repo,
            Some(&snapshot),
            &config.lock_file,
            Some(&candidate.flake_lock),
            Some(&candidate.nfu_lock),
        )?;
        if candidate.report.preview_reused {
            repo.remove_file(&preview_path).map_err(|err| {
                TransactionError::Failure(format!(
                    "prepared the lock pair, but could not consume the saved preview: {err}"
                ))
            })?;
        }
        if let Some(cache) = candidate.update_cache.as_ref()
            && let Ok(serialized) = serde_json::to_string(cache)
        {
            // Persisting the update fast-path cache is best-effort; never fail a completed update.
            let _ = repo.write_file(&repo.update_cache_path(), &serialized);
        }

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

    #[allow(clippy::too_many_arguments)]
    fn prepare_candidate(
        &self,
        wt: &G::Worktree,
        config: &RepoConfig,
        raw_config: &str,
        target: &TargetConfig,
        base_head: &str,
        base_locks: &CheckoutLocks,
        opts: &UpdateOptions,
    ) -> Result<PreparedUpdate> {
        let root = self.repo.root();
        let old_flake = base_locks
            .parse_flake(&root.join("flake.lock"))?
            .unwrap_or_else(FlakeLock::empty);
        let old_nfu_lock = base_locks.parse_nfu(&root.join(&config.lock_file))?;
        old_nfu_lock.validate_paths(&target.name)?;
        let old_overrides = old_nfu_lock.effective_overrides(&target.name);

        if !opts.locked {
            self.report_progress("Resolving flake inputs in the isolated worktree...");
            let start = Instant::now();
            let update = self.nix.flake_update(wt.path(), &opts.inputs);
            if opts.verbose {
                self.verbose(format!(
                    "Input resolution took {:.3}s.",
                    start.elapsed().as_secs_f64()
                ));
            }
            update.map_err(|err| {
                self.map_nix_failure("update", &target.name, "nix flake update failed", &err)
            })?;
        } else if opts.verbose {
            self.verbose("Using the existing flake pins.");
        }

        let flake_path = wt.path().join("flake.lock");
        let flake_lock = match self.repo.read_file(&flake_path)? {
            Some(raw) => raw,
            None => {
                // Nix omits flake.lock for an inputless flake. Store the empty graph
                // so preparation and approval still identify a pair of files.
                let empty = FlakeLock::empty().to_pretty_string()?;
                self.repo.write_file(&flake_path, &empty)?;
                empty
            }
        };
        wt.ensure_tracked_in_worktree("flake.lock")?;
        let parsed_flake =
            flake_lock
                .parse::<FlakeLock>()
                .map_err(|source| TransactionError::LockfileFile {
                    path: flake_path,
                    source,
                })?;

        let candidate = Candidate {
            config,
            target,
            flake_lock: &parsed_flake,
            base_head,
            base_locks,
            verbose: opts.verbose,
        };

        let saved_cache = if !opts.locked
            && !opts.dry_run
            && base_locks.flake.as_deref() == Some(flake_lock.as_str())
            && let Some(base_nfu) = base_locks.nfu.as_deref()
            && !(config.is_multi_target() && !old_nfu_lock.global_overrides().is_empty())
        {
            match self.repo.read_file(&self.repo.update_cache_path()) {
                Ok(Some(raw)) => UpdateCache::parse(&raw).map(|cache| (cache, base_nfu)),
                Ok(None) => None,
                Err(err) if err.is_interrupted() => return Err(TransactionError::Interrupted),
                Err(_) => None,
            }
        } else {
            None
        };

        let flake_digest = digest(&flake_lock);
        let config_digest = digest(raw_config);
        let nfu_build = discovery_fingerprint();
        let mut computed_env: Option<(String, String)> = None;

        if let Some((cached, base_nfu)) = saved_cache {
            let source_tree = wt.tracked_tree_fingerprint(&config.lock_file)?;
            let nix_settings = self
                .nix
                .update_settings_fingerprint(wt.path())
                .map_err(|err| {
                    self.map_nix_failure(
                        "update",
                        &target.name,
                        "could not fingerprint Nix settings",
                        &err,
                    )
                })?;
            let current_fp = UpdateCacheFingerprint {
                flake_lock: flake_digest.clone(),
                override_lock: digest(base_nfu),
                source_tree: source_tree.clone(),
                configuration: config_digest.clone(),
                target: target.name.clone(),
                nix_settings: nix_settings.clone(),
                nfu_build: nfu_build.clone(),
            };

            if cached.fingerprint == current_fp {
                if cached.active_overrides.is_empty() && cached.planned_local_builds.is_empty() {
                    if opts.verbose {
                        self.verbose(
                            "Inputs and tracked source unchanged with no active overrides; reusing previous update result.",
                        );
                    }
                    let report = RunReport {
                        action: RunAction::Update,
                        phase: RunPhase::Preview,
                        target: target.name.clone(),
                        input_diffs: Vec::new(),
                        transitions: Vec::new(),
                        active_overrides: old_overrides,
                        flake_lock_changed: false,
                        nfu_lock_changed: false,
                        planned_local_builds: Vec::new(),
                        preview_reused: false,
                        notes: cached.notes.clone(),
                    };
                    return Ok(PreparedUpdate {
                        flake_lock,
                        nfu_lock: base_nfu.to_owned(),
                        report,
                        update_cache: Some(cached),
                    });
                }

                let start = Instant::now();
                let reprobed = self
                    .reprobe_cached_overrides(
                        wt,
                        &candidate,
                        &cached.policy,
                        &cached.packages,
                        &cached.active_overrides,
                        &cached.planned_local_builds,
                    )
                    .map_err(|diag| self.map_eval_diag("update", &target.name, &diag))?;
                if opts.verbose {
                    self.verbose(format!(
                        "Targeted fallback re-probe took {:.3}s.",
                        start.elapsed().as_secs_f64()
                    ));
                }

                let eval = reprobed.eval;
                let pair = plan_candidate_lock_pair(CandidateLockPairInput {
                    current_flake: base_locks.flake.as_deref(),
                    candidate_flake: &flake_lock,
                    current_nfu_bytes: base_locks.nfu.as_deref(),
                    old_nfu_lock: &old_nfu_lock,
                    old_overrides: &old_overrides,
                    selected_overrides: &eval.selected_overrides,
                    target_name: &target.name,
                    multi_target: config.is_multi_target(),
                })?;

                if reprobed.selections_changed || pair.nfu_lock_changed {
                    let nfu_path = wt.path().join(&config.lock_file);
                    if self.repo.read_file(&nfu_path)?.as_deref() != Some(&pair.new_nfu_bytes) {
                        self.repo.write_file(&nfu_path, &pair.new_nfu_bytes)?;
                    }
                    wt.ensure_tracked_in_worktree(&config.lock_file)?;
                    self.nix
                        .dry_run_installables(wt.path(), &[target.build_installable()])
                        .map_err(|err| {
                            self.map_nix_failure(
                                "update",
                                &target.name,
                                "could not evaluate the prepared target",
                                &err,
                            )
                        })?;
                } else if opts.verbose {
                    self.verbose("Active overrides unchanged; skipping full target dry-run.");
                }

                return build_prepared_update(
                    &old_flake,
                    &parsed_flake,
                    flake_lock,
                    &old_overrides,
                    eval,
                    pair,
                    UpdateCacheFingerprint {
                        flake_lock: flake_digest,
                        override_lock: String::new(),
                        source_tree,
                        configuration: config_digest,
                        target: target.name.clone(),
                        nix_settings,
                        nfu_build,
                    },
                );
            }
            computed_env = Some((source_tree, nix_settings));
        }

        let start = Instant::now();
        let evaluated = self.evaluate_candidate(wt, &candidate);
        if opts.verbose {
            self.verbose(format!(
                "Fallback resolution took {:.3}s.",
                start.elapsed().as_secs_f64()
            ));
        }
        let eval = evaluated.map_err(|diag| self.map_eval_diag("update", &target.name, &diag))?;
        let pair = plan_candidate_lock_pair(CandidateLockPairInput {
            current_flake: base_locks.flake.as_deref(),
            candidate_flake: &flake_lock,
            current_nfu_bytes: base_locks.nfu.as_deref(),
            old_nfu_lock: &old_nfu_lock,
            old_overrides: &old_overrides,
            selected_overrides: &eval.selected_overrides,
            target_name: &target.name,
            multi_target: config.is_multi_target(),
        })?;
        let nfu_path = wt.path().join(&config.lock_file);
        if self.repo.read_file(&nfu_path)?.as_deref() != Some(&pair.new_nfu_bytes) {
            self.repo.write_file(&nfu_path, &pair.new_nfu_bytes)?;
        }
        wt.ensure_tracked_in_worktree(&config.lock_file)?;

        self.nix.dry_run_installables(wt.path(), &[target.build_installable()]).map_err(|err| {
            let prefix = if opts.locked {
                "could not evaluate the target with existing pins (run nfu update if the input graph changed)"
            } else {
                "could not evaluate the prepared target"
            };
            self.map_nix_failure("update", &target.name, prefix, &err)
        })?;

        let (source_tree, nix_settings) = match computed_env {
            Some(env) => env,
            None => (
                wt.tracked_tree_fingerprint(&config.lock_file)?,
                self.nix
                    .update_settings_fingerprint(wt.path())
                    .map_err(|err| {
                        self.map_nix_failure(
                            "update",
                            &target.name,
                            "could not fingerprint Nix settings",
                            &err,
                        )
                    })?,
            ),
        };

        build_prepared_update(
            &old_flake,
            &parsed_flake,
            flake_lock,
            &old_overrides,
            eval,
            pair,
            UpdateCacheFingerprint {
                flake_lock: flake_digest,
                override_lock: String::new(),
                source_tree,
                configuration: config_digest,
                target: target.name.clone(),
                nix_settings,
                nfu_build,
            },
        )
    }
}

fn build_prepared_update(
    old_flake: &FlakeLock,
    parsed_flake: &FlakeLock,
    flake_lock: String,
    old_overrides: &std::collections::BTreeMap<String, crate::lockfile::OverrideEntry>,
    eval: crate::resolution::CandidateEvalResult,
    pair: super::promote::CandidateLockPairPlan,
    mut cache_fingerprint: UpdateCacheFingerprint,
) -> Result<PreparedUpdate> {
    let mut notes = Vec::new();
    notes.extend(eval.notes.iter().cloned());
    append_empty_packages_warning(&eval, &mut notes);
    let active_overrides = pair
        .new_nfu_bytes
        .parse::<NfuLock>()?
        .effective_overrides(&cache_fingerprint.target);
    let transitions = diff_transitions_with_evidence(
        old_overrides,
        &eval.selected_overrides,
        eval.removal_evidence(),
    );
    let planned_local_builds = eval.planned_local_builds;
    cache_fingerprint.override_lock = digest(&pair.new_nfu_bytes);
    let update_cache = UpdateCache::new(
        cache_fingerprint.clone(),
        eval.policy,
        eval.packages,
        active_overrides.clone(),
        planned_local_builds.clone(),
        notes.clone(),
    );
    let report = RunReport {
        action: RunAction::Update,
        phase: RunPhase::Preview,
        target: cache_fingerprint.target,
        input_diffs: compute_input_diffs(old_flake, parsed_flake),
        transitions,
        active_overrides,
        flake_lock_changed: pair.flake_lock_changed,
        nfu_lock_changed: pair.nfu_lock_changed,
        planned_local_builds,
        preview_reused: false,
        notes,
    };
    Ok(PreparedUpdate {
        flake_lock,
        nfu_lock: pair.new_nfu_bytes,
        report,
        update_cache,
    })
}

fn digest(raw: &str) -> String {
    blake3::hash(raw.as_bytes()).to_hex().to_string()
}
