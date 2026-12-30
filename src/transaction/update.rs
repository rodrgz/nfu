use std::collections::BTreeMap;
use std::time::Instant;

use crate::lockfile::{
    FlakeLock, NfuLock, OverrideEntry, OverrideTransition, diff_transitions_with_evidence,
};
use crate::policy::{EffectivePolicy, ManagedPackage, RepoConfig, TargetConfig};
use crate::resolution::{CandidateEvalResult, verify_combined_binaries};
use crate::shared::signal::check_interrupted;

use super::plan::{
    PreparedUpdate, PreviewFingerprint, SavedPreview, UpdateCache, UpdateCacheFingerprint,
};
use super::promote::{CandidateLockPairInput, plan_candidate_lock_pair, write_lock_pair};
use super::workspace::{GitWorkspacePort, WorktreeHandle};
use super::{
    Candidate, CheckoutLocks, Result, RunAction, RunPhase, RunReport, TargetReport,
    TransactionDeps, TransactionError, UpdateOptions, append_empty_packages_warning,
    compute_input_diffs, validate_update_inputs,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn update(&self, opts: &UpdateOptions) -> Result<RunReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let (config, raw_config) = self.read_config()?;
        // Without --target, every configured target is resolved.
        let targets: Vec<&TargetConfig> = match opts.target.as_deref() {
            Some(name) => vec![config.select_target(Some(name))?],
            None => config.targets.values().collect(),
        };
        validate_update_inputs(&opts.inputs)?;

        let snapshot = repo.capture_snapshot(&config.lock_file)?;
        let base_head = repo.snapshot_head(&snapshot);
        let locks = CheckoutLocks::read_snapshot(repo, &snapshot, &config.lock_file)?;
        if opts.locked && locks.flake.is_none() {
            return Err(TransactionError::failure(
                "flake.lock is missing; run nfu update to prepare the initial lock pair",
            ));
        }
        repo.verify_snapshot(&snapshot, &config.lock_file)?;
        locks.parse_nfu(&repo.root().join(&config.lock_file))?;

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
        let run_name = opts.target.as_deref().unwrap_or("all");

        let fingerprint = if opts.dry_run || saved.is_some() {
            let mut inputs = opts.inputs.clone();
            inputs.sort();
            inputs.dedup();
            Some(PreviewFingerprint {
                head: base_head.to_owned(),
                flake_lock: locks.flake.as_deref().map(digest),
                override_lock: locks.nfu.as_deref().map(digest),
                source: wt.tracked_tree_fingerprint(&config.lock_file)?,
                configuration: digest(&raw_config),
                target: opts.target.clone(),
                inputs,
                locked: opts.locked,
                history: self.history.fingerprint()?,
                nix_settings: self.nix.settings_fingerprint(wt.path()).map_err(|err| {
                    self.map_nix_failure(
                        "update",
                        run_name,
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
            None => self.prepare_candidate(
                &wt,
                &config,
                &raw_config,
                &targets,
                base_head,
                &locks,
                opts,
            )?,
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

        // The policy that chose these overrides must still be the one on disk.
        let config_path = repo.root().join("nfu.toml");
        if repo.read_file(&config_path)?.as_deref() != Some(raw_config.as_str()) {
            return Err(TransactionError::failure(
                "nfu.toml changed concurrently; aborting transaction",
            ));
        }
        let outcome = write_lock_pair(
            repo,
            Some(&snapshot),
            &config.lock_file,
            Some(&candidate.flake_lock),
            Some(&candidate.nfu_lock),
        )?;
        // A completed update consumes or supersedes any saved candidate.
        let _ = repo.remove_file(&preview_path);
        self.save_update_caches(&config, &targets, candidate.update_caches);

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

    /// Persisting the fast-path cache is best-effort; never fail a completed
    /// update. Targets that this run did not check keep their entry.
    fn save_update_caches(
        &self,
        config: &RepoConfig,
        checked: &[&TargetConfig],
        prepared: BTreeMap<String, UpdateCache>,
    ) {
        let path = self.repo.update_cache_path();
        let mut caches = match self.repo.read_file(&path) {
            Ok(Some(raw)) => UpdateCache::parse_all(&raw),
            _ => BTreeMap::new(),
        };
        caches.retain(|name, _| {
            config.targets.contains_key(name) && checked.iter().all(|target| target.name != *name)
        });
        caches.extend(prepared);
        if !caches.is_empty()
            && let Ok(serialized) = serde_json::to_string(&caches)
        {
            let _ = self.repo.write_file(&path, &serialized);
        }
    }

    /// Refreshes the inputs once, resolves every target against them and
    /// combines the results into one pair. Any failure leaves nothing behind.
    #[allow(clippy::too_many_arguments)]
    fn prepare_candidate(
        &self,
        wt: &G::Worktree,
        config: &RepoConfig,
        raw_config: &str,
        targets: &[&TargetConfig],
        base_head: &str,
        base_locks: &CheckoutLocks,
        opts: &UpdateOptions,
    ) -> Result<PreparedUpdate> {
        let root = self.repo.root();
        let old_flake = base_locks
            .parse_flake(&root.join("flake.lock"))?
            .unwrap_or_else(FlakeLock::empty);
        let old_nfu_lock = base_locks.parse_nfu(&root.join(&config.lock_file))?;
        for target in targets {
            old_nfu_lock.validate_paths(&target.name)?;
        }
        let run_name = opts.target.as_deref().unwrap_or("all");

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
                self.map_nix_failure("update", run_name, "nix flake update failed", &err)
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

        let run = UpdateRun {
            config,
            raw_config,
            base_head,
            base_locks,
            old_nfu_lock,
            flake_lock,
            parsed_flake,
            opts,
        };
        let saved_caches = self.saved_update_caches(&run)?;
        // The source and Nix settings digests are the same for every target.
        let mut digests = None;
        let mut checked = Vec::with_capacity(targets.len());
        for target in targets {
            let result = self.check_target(wt, &run, target, &saved_caches, &mut digests);
            checked.push(result.map_err(|error| {
                if targets.len() == 1 || matches!(error, TransactionError::Interrupted) {
                    error
                } else {
                    error.reworded(format!("target '{}': {}", target.name, error.message()))
                }
            })?);
        }
        build_prepared_update(&old_flake, run, checked)
    }

    fn saved_update_caches(&self, run: &UpdateRun<'_>) -> Result<BTreeMap<String, UpdateCache>> {
        let unchanged_pins = !run.opts.locked
            && !run.opts.dry_run
            && run.base_locks.flake.as_deref() == Some(run.flake_lock.as_str())
            && run.base_locks.nfu.is_some();
        if !unchanged_pins {
            return Ok(BTreeMap::new());
        }
        match self.repo.read_file(&self.repo.update_cache_path()) {
            Ok(Some(raw)) => Ok(UpdateCache::parse_all(&raw)),
            Ok(None) => Ok(BTreeMap::new()),
            Err(err) if err.is_interrupted() => Err(TransactionError::Interrupted),
            Err(_) => Ok(BTreeMap::new()),
        }
    }

    /// Chooses the overrides of one target and checks the target with them,
    /// reusing what a previous update found when nothing changed for it.
    fn check_target(
        &self,
        wt: &G::Worktree,
        run: &UpdateRun<'_>,
        target: &TargetConfig,
        saved_caches: &BTreeMap<String, UpdateCache>,
        digests: &mut Option<(String, String)>,
    ) -> Result<CheckedTarget> {
        let config = run.config;
        let old_overrides = run.old_nfu_lock.effective_overrides(&target.name);
        let candidate = Candidate {
            config,
            target,
            flake_lock: &run.parsed_flake,
            base_head: run.base_head,
            base_locks: run.base_locks,
            verbose: run.opts.verbose,
        };
        // The source and settings digests are filled in once they are known.
        let cache_key = UpdateCacheFingerprint {
            flake_lock: digest(&run.flake_lock),
            override_lock: String::new(),
            source_tree: String::new(),
            configuration: digest(run.raw_config),
            target: target.name.clone(),
            nix_settings: String::new(),
            nfu_build: self.nix.discovery_fingerprint(),
        };

        if let Some(cached) = saved_caches.get(&target.name) {
            let (source_tree, nix_settings) = self.update_digests(wt, run, target, digests)?;
            let current = UpdateCacheFingerprint {
                override_lock: overrides_digest(&old_overrides)?,
                source_tree,
                nix_settings,
                ..cache_key.clone()
            };

            if cached.fingerprint == current {
                if cached.active_overrides.is_empty() && cached.planned_local_builds.is_empty() {
                    if run.opts.verbose {
                        self.verbose(
                            "Inputs and tracked source unchanged with no active overrides; reusing previous update result.",
                        );
                    }
                    return Ok(CheckedTarget {
                        name: target.name.clone(),
                        selected: old_overrides,
                        transitions: Vec::new(),
                        planned_local_builds: Vec::new(),
                        notes: cached.notes.clone(),
                        fingerprint: current,
                        policy: cached.policy.clone(),
                        packages: cached.packages.clone(),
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
                if run.opts.verbose {
                    self.verbose(format!(
                        "Targeted fallback re-probe took {:.3}s.",
                        start.elapsed().as_secs_f64()
                    ));
                }

                return self.finish_target(
                    wt,
                    run,
                    target,
                    reprobed.eval,
                    Some(reprobed.selections_changed),
                    cache_key,
                    digests,
                );
            }
        }

        let start = Instant::now();
        let evaluated = self.evaluate_candidate(wt, &candidate);
        if run.opts.verbose {
            self.verbose(format!(
                "Fallback resolution took {:.3}s.",
                start.elapsed().as_secs_f64()
            ));
        }
        let eval = evaluated.map_err(|diag| self.map_eval_diag("update", &target.name, &diag))?;
        self.finish_target(wt, run, target, eval, None, cache_key, digests)
    }

    fn update_digests(
        &self,
        wt: &G::Worktree,
        run: &UpdateRun<'_>,
        target: &TargetConfig,
        digests: &mut Option<(String, String)>,
    ) -> Result<(String, String)> {
        if let Some(known) = digests {
            return Ok(known.clone());
        }
        let source_tree = wt.tracked_tree_fingerprint(&run.config.lock_file)?;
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
        Ok(digests.insert((source_tree, nix_settings)).clone())
    }

    /// The end of both paths of `check_target`: writes the target's pair to the
    /// worktree, checks the target with it, and describes the result.
    #[allow(clippy::too_many_arguments)]
    fn finish_target(
        &self,
        wt: &G::Worktree,
        run: &UpdateRun<'_>,
        target: &TargetConfig,
        eval: CandidateEvalResult,
        // Set on the fast path: whether the re-probe changed a selection.
        reprobed_changes: Option<bool>,
        cache_key: UpdateCacheFingerprint,
        digests: &mut Option<(String, String)>,
    ) -> Result<CheckedTarget> {
        let lock_file = &run.config.lock_file;
        let old_overrides = run.old_nfu_lock.effective_overrides(&target.name);
        let pair = plan_candidate_lock_pair(CandidateLockPairInput {
            current_flake: run.base_locks.flake.as_deref(),
            candidate_flake: &run.flake_lock,
            current_nfu_bytes: run.base_locks.nfu.as_deref(),
            old_nfu_lock: &run.old_nfu_lock,
            selected: &BTreeMap::from([(target.name.as_str(), &eval.selected_overrides)]),
            drop_other_targets: false,
        })?;

        // The cached result was checked with an unchanged pair.
        if reprobed_changes.is_none_or(|changed| changed || pair.nfu_lock_changed) {
            let nfu_path = wt.path().join(lock_file);
            if self.repo.read_file(&nfu_path)?.as_deref() != Some(&pair.new_nfu_bytes) {
                self.repo.write_file(&nfu_path, &pair.new_nfu_bytes)?;
            }
            wt.ensure_tracked_in_worktree(lock_file)?;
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
        } else if run.opts.verbose {
            self.verbose("Active overrides unchanged; skipping full target dry-run.");
        }

        let (source_tree, nix_settings) = self.update_digests(wt, run, target, digests)?;
        let mut notes = eval.notes.clone();
        append_empty_packages_warning(&eval, &mut notes);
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
            fingerprint: UpdateCacheFingerprint {
                source_tree,
                nix_settings,
                ..cache_key
            },
            policy: eval.policy,
            packages: eval.packages,
        })
    }
}

/// What every target of a run is checked against.
struct UpdateRun<'a> {
    config: &'a RepoConfig,
    raw_config: &'a str,
    base_head: &'a str,
    base_locks: &'a CheckoutLocks,
    old_nfu_lock: NfuLock,
    flake_lock: String,
    parsed_flake: FlakeLock,
    opts: &'a UpdateOptions,
}

/// One target, resolved and checked.
struct CheckedTarget {
    name: String,
    selected: BTreeMap<String, OverrideEntry>,
    transitions: Vec<OverrideTransition>,
    planned_local_builds: Vec<String>,
    notes: Vec<String>,
    fingerprint: UpdateCacheFingerprint,
    policy: EffectivePolicy,
    packages: Vec<ManagedPackage>,
}

fn build_prepared_update(
    old_flake: &FlakeLock,
    run: UpdateRun<'_>,
    checked: Vec<CheckedTarget>,
) -> Result<PreparedUpdate> {
    let drop_other_targets = run.opts.target.is_none();
    let selected = checked
        .iter()
        .map(|target| (target.name.as_str(), &target.selected))
        .collect();
    let pair = plan_candidate_lock_pair(CandidateLockPairInput {
        current_flake: run.base_locks.flake.as_deref(),
        candidate_flake: &run.flake_lock,
        current_nfu_bytes: run.base_locks.nfu.as_deref(),
        old_nfu_lock: &run.old_nfu_lock,
        selected: &selected,
        drop_other_targets,
    })?;
    drop(selected);
    let lock = pair.new_nfu_bytes.parse::<NfuLock>()?;

    let mut notes = Vec::new();
    let unchecked: Vec<&str> = run
        .config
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
    for mut target in checked {
        let active_overrides = lock.effective_overrides(&target.name);
        target.fingerprint.override_lock = overrides_digest(&active_overrides)?;
        if let Some(cache) = UpdateCache::new(
            target.fingerprint,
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
        input_diffs: compute_input_diffs(old_flake, &run.parsed_flake),
        flake_lock_changed: pair.flake_lock_changed,
        nfu_lock_changed: pair.nfu_lock_changed,
        preview_reused: false,
        notes,
        targets,
    };
    Ok(PreparedUpdate {
        flake_lock: run.flake_lock,
        nfu_lock: pair.new_nfu_bytes,
        report,
        update_caches,
    })
}

fn digest(raw: &str) -> String {
    blake3::hash(raw.as_bytes()).to_hex().to_string()
}

/// A target's cached checks depend on its own overrides, not on the rest of the
/// lock.
fn overrides_digest(overrides: &BTreeMap<String, OverrideEntry>) -> Result<String> {
    Ok(digest(&serde_json::to_string(overrides)?))
}
