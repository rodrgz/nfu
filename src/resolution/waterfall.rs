use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::history::HistoryReadPort;
use crate::lockfile::{
    FlakeLock, NfuLock, OverrideEntry, OverrideReason, OverrideSource, RemovalEvidence,
};
use crate::policy::{EffectivePolicy, FallbackStep, ManagedPackage, RepoConfig, TargetConfig};
use crate::shared::observer::{RunEvent, RunObserverPort};
use crate::shared::signal::check_interrupted;

use super::probe::{
    ProbeContext, ProbeOutcome, discover_packages, package_probe_installables,
    probe_baseline_packages_in_candidate, provenance_marker, resolve_effective_policy,
    verify_override_provenance, verify_primary_input_locked,
};
use super::{
    DryRunPlan, EvalDiag, EvalFailureKind, NixFailure, NixResolutionPort, ReleaseArchivePort,
};

pub(crate) struct CandidateEvalResult {
    pub(crate) policy: EffectivePolicy,
    pub(crate) packages: Vec<ManagedPackage>,
    pub(crate) verified_primary_packages: BTreeSet<String>,
    pub(crate) selected_overrides: BTreeMap<String, OverrideEntry>,
    pub(crate) planned_local_builds: Vec<String>,
    pub(crate) notes: Vec<String>,
}

pub(crate) struct TargetedReprobeResult {
    pub(crate) eval: CandidateEvalResult,
    pub(crate) selections_changed: bool,
}

impl CandidateEvalResult {
    pub(crate) fn removal_evidence(&self) -> RemovalEvidence<'_> {
        if self.policy.fallback.enable {
            RemovalEvidence::Evaluated {
                verified_primary_packages: &self.verified_primary_packages,
                planned_local_builds: &self.planned_local_builds,
            }
        } else {
            RemovalEvidence::FallbackDisabled
        }
    }
}

pub(crate) struct EvaluationContext<'a> {
    pub(crate) nix: &'a dyn NixResolutionPort,
    pub(crate) releases: &'a dyn ReleaseArchivePort,
    pub(crate) history: &'a dyn HistoryReadPort,
    pub(crate) observer: &'a dyn RunObserverPort,
    pub(crate) worktree: &'a Path,
    pub(crate) config: &'a RepoConfig,
    pub(crate) target: &'a TargetConfig,
    pub(crate) candidate_flake_lock: &'a FlakeLock,
    pub(crate) worktree_lock: NfuLock,
    pub(crate) write_lock: &'a dyn Fn(&NfuLock) -> Result<(), EvalDiag>,
    pub(crate) discover_baseline:
        &'a dyn Fn(&EffectivePolicy) -> Result<Vec<ManagedPackage>, EvalDiag>,
    pub(crate) verbose: bool,
}

struct BatchDryRunSummary {
    probe_all: bool,
    has_non_trivial: bool,
    affected_drvs: HashSet<String>,
}

#[derive(Default)]
struct ProbeCache {
    evaluated: HashMap<String, Result<String, NixFailure>>,
    plans: HashMap<String, Result<DryRunPlan, NixFailure>>,
}

#[derive(Default)]
struct PackageSelections {
    verified_primary: BTreeSet<String>,
    overrides: BTreeMap<String, OverrideEntry>,
    planned_local_builds: Vec<String>,
    notes: Vec<String>,
    fallback_probed: bool,
}

pub(crate) fn evaluate_candidate_in_worktree(
    context: &EvaluationContext<'_>,
) -> Result<CandidateEvalResult, EvalDiag> {
    let mut worktree_lock = context.worktree_lock.clone();
    let policy = prepare_candidate_policy(context, &mut worktree_lock)?;
    let steps = policy.fallback_steps();
    log_policy_overview(context, &policy, &steps);

    if !policy.fallback.enable {
        return Ok(CandidateEvalResult {
            policy,
            packages: Vec::new(),
            verified_primary_packages: BTreeSet::new(),
            selected_overrides: BTreeMap::new(),
            planned_local_builds: Vec::new(),
            notes: Vec::new(),
        });
    }

    let mut packages = discover_with_baseline_fallback(context, &policy)?;
    if packages.is_empty() {
        return Ok(CandidateEvalResult {
            policy,
            packages,
            verified_primary_packages: BTreeSet::new(),
            selected_overrides: BTreeMap::new(),
            planned_local_builds: Vec::new(),
            notes: Vec::new(),
        });
    }

    let batch = run_batch_primary_dry_run(context, &packages)?;
    let candidate_primary_rev = context
        .candidate_flake_lock
        .root_input_rev(&policy.inputs.primary);
    let mut selections = PackageSelections::default();
    let probe = ProbeContext {
        nix: context.nix,
        wt_path: context.worktree,
    };

    let resolver = PackageResolver {
        context,
        worktree_lock: &worktree_lock,
        policy: &policy,
        steps: &steps,
        batch: &batch,
        probe: &probe,
        candidate_primary_rev: candidate_primary_rev.as_deref(),
    };

    for pkg in &packages {
        check_interrupted().map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Interrupted))?;
        resolver.resolve_package(pkg, &mut selections)?;
    }

    worktree_lock.set_overrides_for_target(
        &context.target.name,
        context.config.is_multi_target(),
        selections.overrides.clone(),
    );
    (context.write_lock)(&worktree_lock)?;

    verify_combined_lock_and_versions(context, &mut packages, &selections.overrides)?;

    if context.verbose && steps.iter().any(|s| matches!(s, FallbackStep::Cache(_))) {
        context
            .observer
            .emit(RunEvent::Verbose(&context.releases.metrics()));
    }
    Ok(CandidateEvalResult {
        policy,
        packages,
        verified_primary_packages: selections.verified_primary,
        selected_overrides: selections.overrides,
        planned_local_builds: selections.planned_local_builds,
        notes: selections.notes,
    })
}

pub(crate) fn reprobe_cached_overrides_in_worktree(
    context: &EvaluationContext<'_>,
    policy: &EffectivePolicy,
    cached_packages: &[ManagedPackage],
    cached_overrides: &BTreeMap<String, OverrideEntry>,
    cached_planned_local_builds: &[String],
) -> Result<TargetedReprobeResult, EvalDiag> {
    verify_primary_input_locked(context.target, policy, context.candidate_flake_lock)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;

    let mut worktree_lock = context.worktree_lock.clone();
    let mut packages = cached_packages.to_vec();
    let steps = policy.fallback_steps();
    let probe_targets: BTreeSet<&str> = cached_overrides
        .keys()
        .map(String::as_str)
        .chain(cached_planned_local_builds.iter().map(String::as_str))
        .collect();

    if context.verbose {
        let skipped = packages.len().saturating_sub(probe_targets.len());
        context.observer.emit(RunEvent::Verbose(&format!(
            "[{}] fast-path: re-probing {} active/pending package(s) (skipping {skipped} unchanged primary package(s))",
            context.target.name,
            probe_targets.len()
        )));
    }

    let mut selections = PackageSelections::default();
    for pkg in &packages {
        if !probe_targets.contains(pkg.attr.as_str()) {
            selections.verified_primary.insert(pkg.attr.clone());
        }
    }

    let batch = BatchDryRunSummary {
        probe_all: true,
        has_non_trivial: true,
        affected_drvs: HashSet::new(),
    };
    let candidate_primary_rev = context
        .candidate_flake_lock
        .root_input_rev(&policy.inputs.primary);
    let probe = ProbeContext {
        nix: context.nix,
        wt_path: context.worktree,
    };
    let resolver = PackageResolver {
        context,
        worktree_lock: &worktree_lock,
        policy,
        steps: &steps,
        batch: &batch,
        probe: &probe,
        candidate_primary_rev: candidate_primary_rev.as_deref(),
    };

    for pkg in &packages {
        if !probe_targets.contains(pkg.attr.as_str()) {
            continue;
        }
        check_interrupted().map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Interrupted))?;
        resolver.resolve_package(pkg, &mut selections)?;
    }

    worktree_lock.set_overrides_for_target(
        &context.target.name,
        context.config.is_multi_target(),
        selections.overrides.clone(),
    );
    (context.write_lock)(&worktree_lock)?;

    let selections_changed =
        !NfuLock::semantic_overrides_eq(cached_overrides, &selections.overrides)
            || selections.planned_local_builds != cached_planned_local_builds;

    if selections_changed {
        verify_combined_lock_and_versions(context, &mut packages, &selections.overrides)?;
        refresh_recovered_primary_versions(
            context,
            &mut packages,
            cached_overrides,
            &selections.overrides,
        )?;
    }

    if context.verbose
        && selections.fallback_probed
        && steps.iter().any(|s| matches!(s, FallbackStep::Cache(_)))
    {
        context
            .observer
            .emit(RunEvent::Verbose(&context.releases.metrics()));
    }

    Ok(TargetedReprobeResult {
        eval: CandidateEvalResult {
            policy: policy.clone(),
            packages,
            verified_primary_packages: selections.verified_primary,
            selected_overrides: selections.overrides,
            planned_local_builds: selections.planned_local_builds,
            notes: selections.notes,
        },
        selections_changed,
    })
}

fn prepare_candidate_policy(
    context: &EvaluationContext<'_>,
    worktree_lock: &mut NfuLock,
) -> Result<EffectivePolicy, EvalDiag> {
    // Empty this target's overrides before evaluating any package.
    worktree_lock.set_overrides_for_target(
        &context.target.name,
        context.config.is_multi_target(),
        BTreeMap::new(),
    );
    (context.write_lock)(worktree_lock)?;

    context
        .nix
        .preflight_target_eval(context.worktree, context.target)
        .map_err(|e| {
            EvalDiag::from_nix(
                &e,
                "inconclusive network error during evaluation",
                "local module or flake evaluation error",
                EvalFailureKind::LocalModule,
            )
        })?;

    let policy = resolve_effective_policy(
        context.nix,
        context.worktree,
        context.config,
        context.target,
    )
    .map_err(|e| {
        EvalDiag::from_nix(
            &e,
            "network error reading policy",
            "local module error reading programs.nfu policy",
            EvalFailureKind::LocalModule,
        )
    })?;

    verify_primary_input_locked(context.target, &policy, context.candidate_flake_lock)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;

    Ok(policy)
}

fn log_policy_overview(
    context: &EvaluationContext<'_>,
    policy: &EffectivePolicy,
    steps: &[FallbackStep],
) {
    context.observer.emit(RunEvent::Status(&format!(
        "Discovering managed packages for '{}'...",
        context.target.name
    )));
    if context.verbose {
        context.observer.emit(RunEvent::Verbose(&format!(
            "[{}] order: {}",
            context.target.name,
            steps
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" → ")
        )));
        for note in &policy.diagnostics {
            context.observer.emit(RunEvent::Verbose(note));
        }
    }
}

fn discover_with_baseline_fallback(
    context: &EvaluationContext<'_>,
    policy: &EffectivePolicy,
) -> Result<Vec<ManagedPackage>, EvalDiag> {
    match discover_packages(context.nix, context.worktree, context.target, policy) {
        Ok(discovered) if !discovered.incomplete => Ok(discovered.packages),
        Ok(mut discovered) => {
            let base_pkgs = match (context.discover_baseline)(policy) {
                Ok(pkgs) => pkgs,
                Err(diag)
                    if matches!(
                        diag.kind,
                        EvalFailureKind::Network | EvalFailureKind::Interrupted
                    ) =>
                {
                    return Err(diag);
                }
                Err(_) => return Ok(discovered.packages),
            };
            let exclude: HashSet<&str> =
                policy.packages.exclude.iter().map(String::as_str).collect();
            let seen: HashSet<String> = discovered
                .packages
                .iter()
                .map(|pkg| pkg.attr.clone())
                .collect();
            let missing: Vec<ManagedPackage> = base_pkgs
                .into_iter()
                .filter(|pkg| !seen.contains(&pkg.attr) && !exclude.contains(pkg.attr.as_str()))
                .collect();
            if !missing.is_empty() {
                let probed = probe_baseline_packages_in_candidate(
                    context.nix,
                    context.worktree,
                    context.target,
                    &missing,
                )
                .map_err(|e| {
                    EvalDiag::from_nix(
                        &e,
                        "network error probing baseline packages",
                        "",
                        EvalFailureKind::LocalModule,
                    )
                })?;
                discovered.packages.extend(probed);
                discovered.packages.sort_by(|a, b| a.attr.cmp(&b.attr));
            }
            Ok(discovered.packages)
        }
        Err(e) if e.aborts_resolution() => Err(EvalDiag::from_nix(
            &e,
            "network error during package discovery",
            "",
            EvalFailureKind::LocalModule,
        )),
        Err(candidate_error) => match (context.discover_baseline)(policy) {
            Ok(base_pkgs) if !base_pkgs.is_empty() => probe_baseline_packages_in_candidate(
                context.nix,
                context.worktree,
                context.target,
                &base_pkgs,
            )
            .map_err(|e| {
                EvalDiag::from_nix(
                    &e,
                    "network error probing baseline packages",
                    "",
                    EvalFailureKind::LocalModule,
                )
            }),
            Err(diag)
                if matches!(
                    diag.kind,
                    EvalFailureKind::Network | EvalFailureKind::Interrupted
                ) =>
            {
                Err(diag)
            }
            _ => Err(EvalDiag::from_nix(
                &candidate_error,
                "network error during package discovery",
                "local module error during package discovery",
                EvalFailureKind::LocalModule,
            )),
        },
    }
}

fn run_batch_primary_dry_run(
    context: &EvaluationContext<'_>,
    packages: &[ManagedPackage],
) -> Result<BatchDryRunSummary, EvalDiag> {
    context.observer.emit(RunEvent::Status(&format!(
        "Querying binary cache for {} managed package(s)...",
        packages.len()
    )));
    let mut batch_installables = Vec::with_capacity(packages.len());
    for pkg in packages {
        if pkg.eval_ok {
            let insts = package_probe_installables(context.target, pkg)
                .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;
            batch_installables.extend(insts);
        }
    }

    let (batch_plan, batch_failed_eval) = if batch_installables.is_empty() {
        (DryRunPlan::default(), false)
    } else {
        match context
            .nix
            .dry_run_installables(context.worktree, &batch_installables)
        {
            Ok(plan) => (plan, false),
            Err(e) if e.aborts_resolution() => {
                return Err(EvalDiag::from_nix(
                    &e,
                    "network error querying binary cache",
                    "dry-run failed on primary channel",
                    EvalFailureKind::Other,
                ));
            }
            Err(e) => {
                context
                    .nix
                    .preflight_target_eval(context.worktree, context.target)
                    .map_err(|preflight_err| {
                        EvalDiag::from_nix(
                            &preflight_err,
                            "inconclusive network error during evaluation",
                            "local module or flake evaluation error",
                            EvalFailureKind::LocalModule,
                        )
                    })?;
                if context.verbose {
                    context.observer.emit(RunEvent::Verbose(&format!(
                        "batch dry-run failed ({}); isolating per-package probes...",
                        e.summary
                    )));
                }
                (DryRunPlan::default(), true)
            }
        }
    };

    let non_trivial_batch = context
        .nix
        .filter_non_trivial_drvs(&batch_plan.will_be_built);
    if context.verbose && !batch_failed_eval && !batch_installables.is_empty() {
        context.observer.emit(RunEvent::Verbose(&format!(
            "batch dry-run: {} total drv(s), {} non-trivial drv(s), {} path(s) to fetch",
            batch_plan.will_be_built.len(),
            non_trivial_batch.len(),
            batch_plan.will_be_fetched.len()
        )));
    }

    if batch_failed_eval {
        return Ok(BatchDryRunSummary {
            probe_all: true,
            has_non_trivial: true,
            affected_drvs: HashSet::new(),
        });
    }
    if non_trivial_batch.is_empty() {
        return Ok(BatchDryRunSummary {
            probe_all: false,
            has_non_trivial: false,
            affected_drvs: HashSet::new(),
        });
    }

    let package_drvs: Vec<String> = packages
        .iter()
        .filter(|pkg| pkg.eval_ok)
        .map(|pkg| pkg.drv_path.clone())
        .collect();
    let affected_drvs = context
        .nix
        .affected_package_drvs(&package_drvs, &non_trivial_batch);
    let has_split_check_attr = packages
        .iter()
        .any(|pkg| pkg.eval_ok && pkg.check_attr != pkg.attr);
    // Fail-safe: a non-empty non-trivial build list must never be silently skipped.
    if affected_drvs.is_empty() && !has_split_check_attr {
        return Ok(BatchDryRunSummary {
            probe_all: true,
            has_non_trivial: true,
            affected_drvs,
        });
    }
    if context.verbose {
        let isolated = packages
            .iter()
            .filter(|pkg| {
                pkg.eval_ok
                    && (pkg.drv_path.is_empty()
                        || pkg.check_attr != pkg.attr
                        || affected_drvs.contains(&pkg.drv_path))
            })
            .count();
        context.observer.emit(RunEvent::Verbose(&format!(
            "batch dry-run isolated {isolated} of {} package(s) needing individual probe",
            packages.len()
        )));
    }

    Ok(BatchDryRunSummary {
        probe_all: false,
        has_non_trivial: true,
        affected_drvs,
    })
}

struct PackageResolver<'a> {
    context: &'a EvaluationContext<'a>,
    worktree_lock: &'a NfuLock,
    policy: &'a EffectivePolicy,
    steps: &'a [FallbackStep],
    batch: &'a BatchDryRunSummary,
    probe: &'a ProbeContext<'a>,
    candidate_primary_rev: Option<&'a str>,
}

impl PackageResolver<'_> {
    fn write_probe_override(&self, entry: Option<(String, OverrideEntry)>) -> Result<(), EvalDiag> {
        let mut lock = self.worktree_lock.clone();
        lock.set_overrides_for_target(
            &self.context.target.name,
            self.context.config.is_multi_target(),
            entry.into_iter().collect(),
        );
        (self.context.write_lock)(&lock)
    }

    fn resolve_package(
        &self,
        pkg: &ManagedPackage,
        selections: &mut PackageSelections,
    ) -> Result<(), EvalDiag> {
        let context = self.context;
        let policy = self.policy;
        let batch = self.batch;
        let installables = package_probe_installables(context.target, pkg)
            .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;

        let primary_needs_probe = !pkg.eval_ok
            || batch.probe_all
            || (batch.has_non_trivial
                && (pkg.drv_path.is_empty()
                    || pkg.check_attr != pkg.attr
                    || batch.affected_drvs.contains(&pkg.drv_path)));

        if !primary_needs_probe {
            if context.verbose {
                context.observer.emit(RunEvent::Verbose(&format!(
                    "[{}] {} available on primary (batch)",
                    context.target.name, pkg.attr
                )));
            }
            selections.verified_primary.insert(pkg.attr.clone());
            return Ok(());
        }

        // Ensure worktree nfu.lock has NO override for this package while probing primary.
        self.write_probe_override(None)?;

        let primary_outcome = if pkg.eval_ok {
            self.probe.probe_package_candidate(
                &installables,
                pkg,
                &policy.inputs.primary,
                &FallbackStep::Primary,
                None,
            )?
        } else {
            ProbeOutcome::Failed {
                reason: OverrideReason::EvalFailure,
                detail: format!("primary ({}) failed evaluation", policy.inputs.primary),
                log: format!(
                    "Package '{}' failed evaluation on primary channel.\n",
                    pkg.attr
                ),
            }
        };

        let (primary_reason, primary_detail, failure_log) = match primary_outcome {
            outcome @ (ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild) => {
                selections.record(&pkg.attr, &outcome, None);
                return Ok(());
            }
            ProbeOutcome::Failed {
                reason,
                detail,
                log,
            } => {
                context.observer.emit(RunEvent::Status(&format!(
                    "Probing fallback for '{}' ({detail})...",
                    pkg.attr
                )));
                (reason, detail, log)
            }
        };

        self.probe_fallback_steps(
            pkg,
            &installables,
            primary_reason,
            primary_detail,
            failure_log,
            selections,
        )
    }

    fn probe_fallback_steps(
        &self,
        pkg: &ManagedPackage,
        installables: &[String],
        primary_reason: OverrideReason,
        primary_detail: String,
        mut failure_log: String,
        selections: &mut PackageSelections,
    ) -> Result<(), EvalDiag> {
        let context = self.context;
        selections.fallback_probed = true;
        let mut details = vec![primary_detail];
        if context.verbose && !self.steps.contains(&FallbackStep::Secondary) {
            context
                .observer
                .emit(RunEvent::Verbose("secondary disabled by effective policy"));
        }

        let mut cache = ProbeCache::default();
        for step in self.steps.iter().skip(1) {
            let attempts = if matches!(step, FallbackStep::Cache(_)) {
                context.releases.limit()
            } else {
                1
            };
            for index in 0..attempts {
                let (source, label) =
                    match candidate_for_step(context, self.policy, pkg, step, index)? {
                        Candidate::Skip(message) => {
                            if context.verbose {
                                context.observer.emit(RunEvent::Verbose(&message));
                            }
                            if matches!(step, FallbackStep::Secondary) {
                                selections.notes.push(format!("{}: {message}", pkg.attr));
                            }
                            details.push(message);
                            break;
                        }
                        Candidate::Probe(source, label) => (source, label),
                    };
                let probe_entry = source.map(|source| OverrideEntry {
                    source,
                    reason: primary_reason,
                    detail: details.join("; "),
                    candidate_nixpkgs_rev: self.candidate_primary_rev.map(str::to_owned),
                });
                self.write_probe_override(
                    probe_entry.clone().map(|entry| (pkg.attr.clone(), entry)),
                )?;
                let outcome = self.probe_fallback(
                    pkg,
                    installables,
                    step,
                    &label,
                    probe_entry.as_ref(),
                    &mut cache,
                )?;
                match outcome {
                    outcome @ (ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild) => {
                        if context.verbose {
                            context.observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' resolved via {label}",
                                pkg.attr
                            )));
                        }
                        selections.record(&pkg.attr, &outcome, probe_entry);
                        return Ok(());
                    }
                    ProbeOutcome::Failed { detail, log, .. } => {
                        if context.verbose {
                            context.observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' failed on {label}: {detail}",
                                pkg.attr
                            )));
                        }
                        if matches!(step, FallbackStep::Secondary) {
                            selections.notes.push(format!("{}: {detail}", pkg.attr));
                        }
                        details.push(detail);
                        failure_log.push_str(&log);
                    }
                }
            }
        }

        Err(EvalDiag {
            headline: format!("package '{}' failed ({})", pkg.attr, details.join("; ")),
            log: failure_log,
            kind: EvalFailureKind::Other,
        })
    }

    fn probe_fallback(
        &self,
        pkg: &ManagedPackage,
        installables: &[String],
        step: &FallbackStep,
        label: &str,
        probe_entry: Option<&OverrideEntry>,
        cache: &mut ProbeCache,
    ) -> Result<ProbeOutcome, EvalDiag> {
        let Some(entry) = probe_entry else {
            return self
                .probe
                .probe_package_candidate(installables, pkg, label, step, None);
        };
        let marker = provenance_marker(&entry.source)
            .map_err(|err| EvalDiag::from_error(err, EvalFailureKind::LocalModule))?;
        let base = package_installable(self.context.target, &pkg.attr)?;
        let cache_key = format!("{}:{}", marker.attr, marker.expected);
        let result = cache.evaluated.entry(cache_key.clone()).or_insert_with(|| {
            self.context.nix.eval_raw(
                self.context.worktree,
                &format!("{base}.passthru.{}", marker.attr),
            )
        });
        match result {
            Ok(actual) if actual.trim() == marker.expected => {
                if matches!(entry.source, OverrideSource::Input { .. }) {
                    match self
                        .context
                        .nix
                        .eval_raw(self.context.worktree, &format!("{base}.drvPath"))
                    {
                        Ok(_) => {}
                        Err(e) if e.aborts_resolution() => {
                            return Err(EvalDiag::from_nix(
                                &e,
                                &format!(
                                    "inconclusive network error evaluating '{}' ({label})",
                                    pkg.attr
                                ),
                                "",
                                EvalFailureKind::Other,
                            ));
                        }
                        Err(e) => {
                            return Ok(ProbeOutcome::Failed {
                                reason: OverrideReason::EvalFailure,
                                detail: format!("{label} failed evaluation ({})", e.summary),
                                log: e.format_diagnostic(),
                            });
                        }
                    }
                    return self.probe.probe_package_candidate(
                        installables,
                        pkg,
                        label,
                        step,
                        None,
                    );
                }
                let plan = cache.plans.entry(cache_key).or_insert_with(|| {
                    self.context
                        .nix
                        .dry_run_installables(self.context.worktree, installables)
                });
                self.probe.probe_package_candidate(
                    installables,
                    pkg,
                    label,
                    step,
                    Some(plan.clone()),
                )
            }
            Err(e)
                if !e.aborts_resolution()
                    && (e.stderr.contains("not found in fallback package set")
                        || e.stderr.contains("is marked as broken")
                        || e.stderr
                            .contains("is not available on the requested hostPlatform")) =>
            {
                Ok(ProbeOutcome::Failed {
                    reason: OverrideReason::EvalFailure,
                    detail: format!("{label}: package unavailable"),
                    log: e.format_diagnostic(),
                })
            }
            Ok(_) => Err(overlay_failure(&pkg.attr, marker.expected, None)),
            Err(err) => Err(overlay_failure(&pkg.attr, marker.expected, Some(err))),
        }
    }
}

fn verify_combined_lock_and_versions(
    context: &EvaluationContext<'_>,
    packages: &mut [ManagedPackage],
    selected_overrides: &BTreeMap<String, OverrideEntry>,
) -> Result<(), EvalDiag> {
    // Check the combined lock again. Another overlay may have replaced a
    // package after the isolated probe, even with a successful system build.
    for pkg in packages {
        let Some(entry) = selected_overrides.get(&pkg.attr) else {
            continue;
        };
        let base = package_installable(context.target, &pkg.attr)?;
        verify_override_provenance(
            context.nix,
            context.worktree,
            context.candidate_flake_lock,
            &base,
            &entry.source,
            &format!("'{}'", pkg.attr),
        )
        .map_err(|e| {
            EvalDiag::from_nix(
                &e,
                &format!(
                    "network error verifying '{}' ({})",
                    pkg.attr,
                    entry.source.display_label()
                ),
                "override verification failed",
                EvalFailureKind::LocalModule,
            )
        })?;
        match context
            .nix
            .eval_raw(context.worktree, &format!("{base}.version"))
        {
            Ok(version) => pkg.version = version,
            Err(e) if e.aborts_resolution() => {
                return Err(EvalDiag::from_nix(
                    &e,
                    "reading package version",
                    "",
                    EvalFailureKind::Other,
                ));
            }
            Err(_) => pkg.version.clear(),
        }
    }
    Ok(())
}

fn refresh_recovered_primary_versions(
    context: &EvaluationContext<'_>,
    packages: &mut [ManagedPackage],
    cached_overrides: &BTreeMap<String, OverrideEntry>,
    selected_overrides: &BTreeMap<String, OverrideEntry>,
) -> Result<(), EvalDiag> {
    for pkg in packages {
        if cached_overrides.contains_key(&pkg.attr) && !selected_overrides.contains_key(&pkg.attr) {
            let base = package_installable(context.target, &pkg.attr)?;
            match context
                .nix
                .eval_raw(context.worktree, &format!("{base}.version"))
            {
                Ok(version) => pkg.version = version,
                Err(e) if e.aborts_resolution() => {
                    return Err(EvalDiag::from_nix(
                        &e,
                        "reading package version",
                        "",
                        EvalFailureKind::Other,
                    ));
                }
                Err(_) => pkg.version.clear(),
            }
        }
    }
    Ok(())
}

impl PackageSelections {
    fn record(
        &mut self,
        attr: &str,
        outcome: &ProbeOutcome,
        override_entry: Option<OverrideEntry>,
    ) {
        match (override_entry, outcome) {
            (Some(entry), _) => {
                self.overrides.insert(attr.to_string(), entry);
            }
            (None, ProbeOutcome::Passed) => {
                self.verified_primary.insert(attr.to_string());
            }
            (None, ProbeOutcome::PlannedLocalBuild) => {
                self.planned_local_builds.push(attr.to_string());
            }
            (None, ProbeOutcome::Failed { .. }) => unreachable!("recording a failed probe"),
        }
    }
}

fn package_installable(target: &TargetConfig, attr: &str) -> Result<String, EvalDiag> {
    target
        .pkg_installable(attr)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))
}

fn overlay_failure(attr: &str, rev: &str, error: Option<&NixFailure>) -> EvalDiag {
    let message = format!(
        "cannot verify '{attr}' at {rev}: check that the target applies nfu.lib.mkOverlay with the candidate lock and matching target"
    );
    match error {
        Some(e) => EvalDiag::from_nix(
            e,
            "network error verifying overlay",
            &message,
            EvalFailureKind::LocalModule,
        ),
        None => EvalDiag::from_error(message, EvalFailureKind::LocalModule),
    }
}

enum Candidate {
    Skip(String),
    Probe(Option<OverrideSource>, String),
}

fn candidate_for_step(
    context: &EvaluationContext<'_>,
    policy: &EffectivePolicy,
    pkg: &ManagedPackage,
    step: &FallbackStep,
    index: usize,
) -> Result<Candidate, EvalDiag> {
    let limit = context.releases.limit();
    let (source, label) = match step {
        FallbackStep::Primary => unreachable!("primary is always first"),
        FallbackStep::Build => (None, format!("build {}", policy.inputs.primary)),
        FallbackStep::Secondary => {
            let Some(input) = policy.inputs.secondary.as_ref() else {
                return Ok(Candidate::Skip("secondary input is not configured".into()));
            };
            if let Err(err) = context.candidate_flake_lock.root_input_locked(input) {
                return Ok(Candidate::Skip(format!(
                    "secondary input '{input}' not found in flake.lock ({err})"
                )));
            }
            (
                Some(OverrideSource::Input {
                    input: input.clone(),
                }),
                input.clone(),
            )
        }
        FallbackStep::LastKnownGood => {
            let Some(record) = context
                .history
                .last_working_primary(&context.target.name, &policy.inputs.primary, &pkg.attr)
                .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))?
            else {
                if context.verbose {
                    let diagnostic = context.history.primary_history_diagnostic(
                        &context.target.name,
                        &policy.inputs.primary,
                        &pkg.attr,
                    );
                    context.observer.emit(RunEvent::Verbose(&diagnostic));
                }
                return Ok(Candidate::Skip(format!(
                    "no validated primary revision in local history for '{}'",
                    policy.inputs.primary
                )));
            };
            let label = format!("last-known-good ({})", record.locked.short_rev());
            (
                Some(OverrideSource::LastKnownGood {
                    locked: record.locked,
                    approved_commit: record.approved_commit,
                }),
                label,
            )
        }
        FallbackStep::Cache(_) => {
            let channel = context
                .releases
                .describe(context.candidate_flake_lock, &policy.inputs.primary);
            if context.verbose && index == 0 {
                context.observer.emit(RunEvent::Verbose(&format!(
                    "[{}] {channel} {} {step}, limit {limit}",
                    pkg.attr, policy.inputs.primary
                )));
            }
            let Some(locked) = context.releases.source(
                context.candidate_flake_lock,
                &policy.inputs.primary,
                index,
                context.worktree,
            )?
            else {
                let description = context
                    .releases
                    .describe(context.candidate_flake_lock, &policy.inputs.primary);
                return Ok(Candidate::Skip(format!(
                    "{description}: exhausted {index} earlier releases"
                )));
            };
            let channel_label = short_channel_label(&channel);
            let label = format!(
                "{channel_label} {}/{limit} ({}) {step}",
                index + 1,
                locked.short_rev()
            );
            (Some(OverrideSource::Release { locked }), label)
        }
    };
    Ok(Candidate::Probe(source, label))
}

fn short_channel_label(description: &str) -> &str {
    let Some((name, rest)) = description.split_once(' ') else {
        return description;
    };
    let rev = rest.split_once(' ').map_or(rest, |(sha, _)| sha);
    if rev.len() == 40 && rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        name
    } else {
        description
    }
}
