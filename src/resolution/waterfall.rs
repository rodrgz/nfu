use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use crate::history::HistoryReadPort;
use crate::lockfile::{
    FlakeLock, NfuLock, OverrideEntry, OverrideReason, OverrideSource, RemovalEvidence,
};
use crate::policy::{EffectivePolicy, FallbackStep, ManagedPackage, RepoConfig, TargetConfig};
use crate::shared::observer::{RunEvent, RunObserverPort};
use crate::shared::signal::check_interrupted;

use super::probe::{
    ProbeContext, ProbeOutcome, discover_packages, probe_baseline_packages_in_candidate,
    resolve_effective_policy,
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
}

impl CandidateEvalResult {
    pub(crate) fn removal_evidence(&self) -> RemovalEvidence<'_> {
        if self.policy.fallback.enable {
            RemovalEvidence::Evaluated {
                verified_primary_packages: &self.verified_primary_packages,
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
    pub(crate) dry_run_only: bool,
    pub(crate) verbose: bool,
}

struct BatchDryRunSummary {
    batch_failed_eval: bool,
    has_non_trivial_builds: bool,
}

#[derive(Default)]
struct ProbeCache {
    evaluated: HashMap<String, Result<String, NixFailure>>,
    plans: HashMap<String, Result<DryRunPlan, NixFailure>>,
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
        });
    }

    let batch = run_batch_primary_dry_run(context, &packages)?;
    let candidate_primary_rev = context
        .candidate_flake_lock
        .root_input_rev(&policy.inputs.primary);
    let mut verified_primary_packages: BTreeSet<String> = BTreeSet::new();
    let mut selected_overrides: BTreeMap<String, OverrideEntry> = BTreeMap::new();
    let mut planned_local_builds: Vec<String> = Vec::new();
    let probe = ProbeContext {
        nix: context.nix,
        wt_path: context.worktree,
        policy: &policy,
        dry_run_only: context.dry_run_only,
        verbose: context.verbose,
        observer: context.observer,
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
        resolver.resolve_package(
            pkg,
            &mut verified_primary_packages,
            &mut selected_overrides,
            &mut planned_local_builds,
        )?;
    }

    // Write final minimal overrides into the worktree nfu.lock before Step 4 full validation.
    worktree_lock.set_overrides_for_target(
        &context.target.name,
        context.config.is_multi_target(),
        selected_overrides.clone(),
    );
    (context.write_lock)(&worktree_lock)?;

    verify_combined_lock_and_versions(context, &mut packages, &selected_overrides)?;

    if context.verbose && steps.iter().any(|s| matches!(s, FallbackStep::Cache(_))) {
        context
            .observer
            .emit(RunEvent::Verbose(&context.releases.metrics()));
    }
    Ok(CandidateEvalResult {
        policy,
        packages,
        verified_primary_packages,
        selected_overrides,
        planned_local_builds,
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

    context
        .candidate_flake_lock
        .root_input_locked(&policy.inputs.primary)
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
        Ok(pkgs) => Ok(pkgs),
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
            let inst = context
                .target
                .pkg_installable(&pkg.check_attr)
                .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;
            batch_installables.push(inst);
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
    let has_non_trivial_builds = !non_trivial_batch.is_empty();

    Ok(BatchDryRunSummary {
        batch_failed_eval,
        has_non_trivial_builds,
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
        verified_primary_packages: &mut BTreeSet<String>,
        selected_overrides: &mut BTreeMap<String, OverrideEntry>,
        planned_local_builds: &mut Vec<String>,
    ) -> Result<(), EvalDiag> {
        let context = self.context;
        let policy = self.policy;
        let batch = self.batch;
        let inst = context
            .target
            .pkg_installable(&pkg.check_attr)
            .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;

        let primary_needs_probe =
            !pkg.eval_ok || batch.batch_failed_eval || batch.has_non_trivial_builds;

        if !primary_needs_probe {
            // Fast path: 0 local builds in batched dry-run -> approved on primary!
            if context.verbose {
                context.observer.emit(RunEvent::Verbose(&format!(
                    "[{}] {} available on primary (batch)",
                    context.target.name, pkg.attr
                )));
            }
            verified_primary_packages.insert(pkg.attr.clone());
            return Ok(());
        }

        // Ensure worktree nfu.lock has NO override for this package while probing primary.
        self.write_probe_override(None)?;

        let primary_outcome = if pkg.eval_ok {
            self.probe.probe_package_candidate(
                &inst,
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
                record_selected_package(
                    &pkg.attr,
                    &outcome,
                    None,
                    verified_primary_packages,
                    selected_overrides,
                    planned_local_builds,
                );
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
            &inst,
            primary_reason,
            primary_detail,
            failure_log,
            verified_primary_packages,
            selected_overrides,
            planned_local_builds,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_fallback_steps(
        &self,
        pkg: &ManagedPackage,
        inst: &str,
        primary_reason: OverrideReason,
        primary_detail: String,
        mut failure_log: String,
        verified_primary_packages: &mut BTreeSet<String>,
        selected_overrides: &mut BTreeMap<String, OverrideEntry>,
        planned_local_builds: &mut Vec<String>,
    ) -> Result<(), EvalDiag> {
        let context = self.context;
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
                if matches!(step, FallbackStep::Build)
                    && matches!(primary_reason, OverrideReason::BuildFailure)
                {
                    // The package exception already attempted this build.
                    break;
                }
                let (source, label) =
                    match candidate_for_step(context, self.policy, pkg, step, index)? {
                        Candidate::Skip(message) => {
                            if context.verbose {
                                context.observer.emit(RunEvent::Verbose(&message));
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
                let outcome =
                    self.probe_fallback(pkg, inst, step, &label, probe_entry.as_ref(), &mut cache)?;
                match outcome {
                    outcome @ (ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild) => {
                        if context.verbose {
                            context.observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' resolved via {label}",
                                pkg.attr
                            )));
                        }
                        record_selected_package(
                            &pkg.attr,
                            &outcome,
                            probe_entry,
                            verified_primary_packages,
                            selected_overrides,
                            planned_local_builds,
                        );
                        return Ok(());
                    }
                    ProbeOutcome::Failed { detail, log, .. } => {
                        if context.verbose {
                            context.observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' failed on {label}: {detail}",
                                pkg.attr
                            )));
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
        inst: &str,
        step: &FallbackStep,
        label: &str,
        probe_entry: Option<&OverrideEntry>,
        cache: &mut ProbeCache,
    ) -> Result<ProbeOutcome, EvalDiag> {
        if matches!(
            probe_entry.map(|entry| &entry.source),
            Some(OverrideSource::Input { .. })
        ) {
            let base = package_installable(self.context.target, &pkg.attr)?;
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
        }

        let pinned = probe_entry.and_then(|entry| pinned_revision(&entry.source));
        let Some(rev) = pinned else {
            return self
                .probe
                .probe_package_candidate(inst, pkg, label, step, None);
        };

        let base = package_installable(self.context.target, &pkg.attr)?;
        let result = cache.evaluated.entry(rev.to_owned()).or_insert_with(|| {
            self.context.nix.eval_raw(
                self.context.worktree,
                &format!("{base}.passthru.nfuRevision"),
            )
        });
        match result {
            Ok(actual) if actual.trim() == rev => {
                let plan = cache.plans.entry(rev.to_owned()).or_insert_with(|| {
                    self.context
                        .nix
                        .dry_run_installables(self.context.worktree, &[inst.to_owned()])
                });
                self.probe
                    .probe_package_candidate(inst, pkg, label, step, Some(plan.clone()))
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
            Ok(_) => Err(overlay_failure(&pkg.attr, rev, None)),
            Err(err) => Err(overlay_failure(&pkg.attr, rev, Some(err))),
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
        match &entry.source {
            OverrideSource::Release { locked } | OverrideSource::LastKnownGood { locked, .. } => {
                if let Some(expected) = locked.rev() {
                    let actual = context
                        .nix
                        .eval_raw(context.worktree, &format!("{base}.passthru.nfuRevision"))
                        .map_err(|e| overlay_failure(&pkg.attr, expected, Some(&e)))?;
                    if actual.trim() != expected {
                        return Err(overlay_failure(&pkg.attr, expected, None));
                    }
                }
            }
            OverrideSource::Input { input } => {
                context
                    .nix
                    .eval_raw(context.worktree, &format!("{base}.drvPath"))
                    .map_err(|e| {
                        EvalDiag::from_nix(
                            &e,
                            &format!("network error verifying '{}' from '{input}'", pkg.attr),
                            &format!(
                                "cannot verify '{}' from secondary input '{input}'",
                                pkg.attr
                            ),
                            EvalFailureKind::LocalModule,
                        )
                    })?;
            }
        }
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

fn record_selected_package(
    pkg_attr: &str,
    outcome: &ProbeOutcome,
    override_entry: Option<OverrideEntry>,
    verified_primary_packages: &mut BTreeSet<String>,
    selected_overrides: &mut BTreeMap<String, OverrideEntry>,
    planned_local_builds: &mut Vec<String>,
) {
    if matches!(outcome, ProbeOutcome::PlannedLocalBuild)
        && !planned_local_builds
            .iter()
            .any(|attr| attr.as_str() == pkg_attr)
    {
        planned_local_builds.push(pkg_attr.to_string());
    }
    match override_entry {
        Some(entry) => {
            selected_overrides.insert(pkg_attr.to_string(), entry);
        }
        None => {
            verified_primary_packages.insert(pkg_attr.to_string());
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
                let message = context.history.primary_history_diagnostic(
                    &context.target.name,
                    &policy.inputs.primary,
                    &pkg.attr,
                );
                return Ok(Candidate::Skip(message));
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
            let label = format!(
                "{channel} {}/{limit} ({}) {step}",
                index + 1,
                locked.short_rev()
            );
            (Some(OverrideSource::Release { locked }), label)
        }
    };
    Ok(Candidate::Probe(source, label))
}

fn pinned_revision(source: &OverrideSource) -> Option<&str> {
    match source {
        OverrideSource::Release { locked } | OverrideSource::LastKnownGood { locked, .. } => {
            locked.rev()
        }
        OverrideSource::Input { .. } => None,
    }
}
