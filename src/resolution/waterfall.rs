use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::history::HistoryReadPort;
use crate::lockfile::{
    FlakeLock, NfuLock, OverrideEntry, OverrideReason, OverrideSource, RemovalEvidence,
};
use crate::policy::{
    DiscoveredPackages, EffectivePolicy, FallbackStep, ManagedPackage, RepoConfig, TargetConfig,
    redact_cache_url_in,
};
use crate::shared::failure::FailureKind;
use crate::shared::observer::{RunEvent, RunObserverPort};
use crate::shared::signal::check_interrupted;

use super::probe::{
    ProbeContext, ProbeOutcome, discover_packages, evaluation_error, overlay_missing,
    package_probe_installables, provenance_marker, recover_discovery, resolve_effective_policy,
    verify_overrides, verify_primary_input_locked,
};
use super::{
    DryRunPlan, EvalDiag, Inspection, NixFailure, NixResolutionPort, PackageQuery,
    ReleaseArchivePort,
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
    pub(crate) discover_baseline: &'a dyn Fn() -> Result<DiscoveredPackages, EvalDiag>,
    pub(crate) verbose: bool,
}

struct BatchDryRunSummary {
    probe_all: bool,
    has_non_trivial: bool,
    affected_drvs: HashSet<String>,
}

#[derive(Default)]
struct ProbeCache {
    evaluated: HashMap<String, Result<Vec<Inspection>, NixFailure>>,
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
    };

    for pkg in &packages {
        check_interrupted().map_err(|e| EvalDiag::from_error(e, FailureKind::Interrupted))?;
        resolver.resolve_package(pkg, &mut selections)?;
    }

    worktree_lock.set_overrides_for_target(&context.target.name, selections.overrides.clone());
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
        .map_err(|e| EvalDiag::from_error(e, FailureKind::Failure))?;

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
    };

    for pkg in &packages {
        if !probe_targets.contains(pkg.attr.as_str()) {
            continue;
        }
        check_interrupted().map_err(|e| EvalDiag::from_error(e, FailureKind::Interrupted))?;
        resolver.resolve_package(pkg, &mut selections)?;
    }

    worktree_lock.set_overrides_for_target(&context.target.name, selections.overrides.clone());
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
    worktree_lock.set_overrides_for_target(&context.target.name, BTreeMap::new());
    (context.write_lock)(worktree_lock)?;

    context
        .nix
        .preflight_target_eval(context.worktree, context.target)
        .map_err(|e| {
            EvalDiag::from_nix(
                &e,
                "inconclusive network error during evaluation",
                "local module or flake evaluation error",
                FailureKind::Failure,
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
            FailureKind::Failure,
        )
    })?;

    verify_primary_input_locked(context.target, &policy, context.candidate_flake_lock)
        .map_err(|e| EvalDiag::from_error(e, FailureKind::Failure))?;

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
    let mut candidate = discover_packages(context.nix, context.worktree, context.target, policy)
        .map_err(|error| {
            EvalDiag::from_nix(
                &error,
                "network error during package discovery",
                &format!(
                    "package discovery failed for target '{}'",
                    context.target.name
                ),
                FailureKind::Failure,
            )
        })?;
    let Some(first_issue) = candidate.unresolved.first() else {
        return Ok(candidate.packages);
    };
    let baseline = (context.discover_baseline)().map_err(|mut diag| {
        diag.headline = format!(
            "{}: {}",
            first_issue.describe(&context.target.name),
            diag.headline
        );
        diag
    })?;

    // A partial list cannot confirm the removal of a previously managed package.
    let mut required: BTreeMap<String, Option<String>> = context
        .worktree_lock
        .effective_overrides(&context.target.name)
        .into_keys()
        .filter(|attr| {
            !candidate
                .packages
                .iter()
                .any(|package| &package.attr == attr)
        })
        .filter(|attr| {
            !policy.packages.exclude.contains(attr) || policy.packages.include.contains(attr)
        })
        .map(|attr| (attr, None))
        .collect();
    for issue in &candidate.unresolved {
        if let Some(attr) = &issue.attr {
            required.entry(attr.clone()).or_default();
        }
    }
    for (attr, check) in &mut required {
        *check = baseline
            .unresolved
            .iter()
            .find_map(|issue| {
                (issue.attr.as_ref() == Some(attr))
                    .then_some(issue.check_attr.as_ref())
                    .flatten()
            })
            .or_else(|| {
                baseline
                    .packages
                    .iter()
                    .find(|pkg| &pkg.attr == attr)
                    .map(|pkg| &pkg.check_attr)
            })
            .cloned();
    }
    recover_discovery(
        context.nix,
        context.worktree,
        context.target,
        &policy.packages,
        &mut candidate,
        required,
    )
    .map_err(|error| {
        EvalDiag::from_nix(
            &error,
            "network error recovering package discovery",
            "package discovery is incomplete",
            FailureKind::Failure,
        )
    })?;
    Ok(candidate.packages)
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
                .map_err(|e| EvalDiag::from_error(e, FailureKind::Failure))?;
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
                    FailureKind::Failure,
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
                            FailureKind::Failure,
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
}

impl PackageResolver<'_> {
    fn write_probe_override(&self, entry: Option<(String, OverrideEntry)>) -> Result<(), EvalDiag> {
        let mut lock = self.worktree_lock.clone();
        lock.set_overrides_for_target(&self.context.target.name, entry.into_iter().collect());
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
            .map_err(|e| EvalDiag::from_error(e, FailureKind::Failure))?;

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
            self.primary_does_not_evaluate(pkg)?
        };

        let (primary_reason, primary_detail, failure_log) = match primary_outcome {
            outcome @ (ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild) => {
                selections.record(&pkg.attr, &outcome, None);
                return Ok(());
            }
            ProbeOutcome::Failed {
                reason,
                detail,
                cause,
                log,
            } => {
                let shown = explain(&detail, cause.as_deref());
                context.observer.emit(RunEvent::Status(&format!(
                    "Probing fallback for '{}' ({shown})...",
                    pkg.attr
                )));
                (reason, (detail, shown), log)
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

    /// Discovery only says that the primary package does not evaluate, so Nix
    /// is asked for the reason.
    fn primary_does_not_evaluate(&self, pkg: &ManagedPackage) -> Result<ProbeOutcome, EvalDiag> {
        let context = self.context;
        let label = format!("primary ({})", self.policy.inputs.primary);
        let ask =
            |attr: &str| evaluation_error(context.nix, context.worktree, context.target, attr);
        let error = match ask(&pkg.attr) {
            Ok(None) if pkg.check_attr != pkg.attr => ask(&pkg.check_attr),
            answer => answer,
        }
        .map_err(|error| inconclusive_evaluation(&error, &pkg.attr, &label))?;
        let header = format!(
            "Package '{}' failed evaluation on primary channel.\n",
            pkg.attr
        );
        Ok(self.does_not_evaluate(&label, error.as_ref(), header))
    }

    /// What Nix said goes to the terminal and after `log`, never into the lock.
    fn does_not_evaluate(
        &self,
        label: &str,
        error: Option<&NixFailure>,
        mut log: String,
    ) -> ProbeOutcome {
        if let Some(error) = error {
            log.push_str(&error.format_diagnostic());
        }
        let redact = |text: String| {
            self.steps.iter().fold(text, |text, step| match step {
                FallbackStep::Cache(url) => redact_cache_url_in(&text, url.as_str()),
                _ => text,
            })
        };
        ProbeOutcome::Failed {
            reason: OverrideReason::EvalFailure,
            detail: format!("{label} failed evaluation"),
            cause: error.map(|error| redact(error.summary.clone())),
            log: redact(log),
        }
    }

    fn probe_fallback_steps(
        &self,
        pkg: &ManagedPackage,
        installables: &[String],
        primary_reason: OverrideReason,
        // The lock's sentence and what the terminal says.
        primary_detail: (String, String),
        mut failure_log: String,
        selections: &mut PackageSelections,
    ) -> Result<(), EvalDiag> {
        let context = self.context;
        selections.fallback_probed = true;
        let (mut details, mut shown) = (vec![primary_detail.0], vec![primary_detail.1]);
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
                            details.push(message.clone());
                            shown.push(message);
                            break;
                        }
                        Candidate::Probe(source, label) => (source, label),
                    };
                let probe_entry = source.map(|source| OverrideEntry {
                    source,
                    reason: primary_reason,
                    detail: details.join("; "),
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
                    ProbeOutcome::Failed {
                        detail, cause, log, ..
                    } => {
                        let failed = explain(&detail, cause.as_deref());
                        if context.verbose {
                            context.observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' failed on {label}: {failed}",
                                pkg.attr
                            )));
                        }
                        if matches!(step, FallbackStep::Secondary) {
                            selections.notes.push(format!("{}: {failed}", pkg.attr));
                        }
                        details.push(detail);
                        shown.push(failed);
                        failure_log.push_str(&log);
                    }
                }
            }
        }

        Err(EvalDiag {
            headline: format!("package '{}' failed ({})", pkg.attr, shown.join("; ")),
            log: failure_log,
            kind: FailureKind::NoAcceptableSource,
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
            // The `build` step: the primary package again.
            if !pkg.eval_ok {
                return Ok(self.does_not_evaluate(label, None, String::new()));
            }
            return self
                .probe
                .probe_package_candidate(installables, pkg, label, step, None);
        };
        let context = self.context;
        let marker = provenance_marker(&entry.source)
            .map_err(|err| EvalDiag::from_error(err, FailureKind::Failure))?;
        let inconclusive = |error: NixFailure| inconclusive_evaluation(&error, &pkg.attr, label);
        let cache_key = format!("{}:{}", marker.attr, marker.expected);
        let inspected = cache.evaluated.entry(cache_key.clone()).or_insert_with(|| {
            context
                .nix
                .inspect_packages(context.worktree, context.target, &[PackageQuery::of(pkg)])
        });
        match inspected.as_ref().map(Vec::as_slice) {
            Ok([Inspection::Evaluated(found)]) => {
                if found.marker(marker.attr) != marker.expected {
                    return Err(overlay_failure(&pkg.attr, marker.expected));
                }
                let plan = (!matches!(entry.source, OverrideSource::Input { .. })).then(|| {
                    cache
                        .plans
                        .entry(cache_key)
                        .or_insert_with(|| {
                            context
                                .nix
                                .dry_run_installables(context.worktree, installables)
                        })
                        .clone()
                });
                self.probe
                    .probe_package_candidate(installables, pkg, label, step, plan)
            }
            Ok([Inspection::Failed { attr }]) => {
                let error = evaluation_error(context.nix, context.worktree, context.target, attr)
                    .map_err(inconclusive)?;
                Ok(self.does_not_evaluate(label, error.as_ref(), String::new()))
            }
            Ok(_) => Err(overlay_failure(&pkg.attr, marker.expected)),
            // Exit status 0 means that the answer was unreadable.
            Err(error) if error.aborts_resolution() || error.exit_code == Some(0) => {
                Err(inconclusive(error.clone()))
            }
            // `tryEval` does not catch type errors. When the package set still
            // evaluates, the error is this package's.
            Err(error) => {
                context
                    .nix
                    .check_package_set(context.worktree, context.target)
                    .map_err(|set_error| {
                        EvalDiag::from_nix(
                            &set_error,
                            "inconclusive network error during evaluation",
                            "local module or flake evaluation error",
                            FailureKind::Failure,
                        )
                    })?;
                Ok(self.does_not_evaluate(label, Some(error), String::new()))
            }
        }
    }
}

fn inconclusive_evaluation(error: &NixFailure, attr: &str, label: &str) -> EvalDiag {
    EvalDiag::from_nix(
        error,
        &format!("inconclusive network error evaluating '{attr}' ({label})"),
        "",
        FailureKind::Failure,
    )
}

fn verify_combined_lock_and_versions(
    context: &EvaluationContext<'_>,
    packages: &mut [ManagedPackage],
    selected_overrides: &BTreeMap<String, OverrideEntry>,
) -> Result<(), EvalDiag> {
    // Check the combined lock again. Another overlay may have replaced a
    // package after the isolated probe, even with a successful system build.
    let overridden: Vec<_> = packages
        .iter()
        .filter_map(|pkg| {
            let entry = selected_overrides.get(&pkg.attr)?;
            Some((PackageQuery::of(pkg), &entry.source))
        })
        .collect();
    let versions = verify_overrides(
        context.nix,
        context.worktree,
        context.candidate_flake_lock,
        context.target,
        &overridden,
    )
    .map_err(|e| {
        EvalDiag::from_nix(
            &e,
            "network error verifying the overrides",
            "override verification failed",
            FailureKind::Failure,
        )
    })?;
    for (pkg, version) in packages
        .iter_mut()
        .filter(|pkg| selected_overrides.contains_key(&pkg.attr))
        .zip(versions)
    {
        pkg.version = version;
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
                        FailureKind::Failure,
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

fn explain(detail: &str, cause: Option<&str>) -> String {
    cause.map_or_else(|| detail.to_owned(), |cause| format!("{detail} ({cause})"))
}

fn package_installable(target: &TargetConfig, attr: &str) -> Result<String, EvalDiag> {
    target
        .pkg_installable(attr)
        .map_err(|e| EvalDiag::from_error(e, FailureKind::Failure))
}

fn overlay_failure(attr: &str, rev: &str) -> EvalDiag {
    EvalDiag::from_error(
        overlay_missing(&format!("'{attr}'"), rev),
        FailureKind::Failure,
    )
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
                .map_err(|e| {
                    let kind = e.kind();
                    EvalDiag::from_error(e, kind)
                })?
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
