use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::history::HistoryLedgerPort;
use crate::lockfile::{FlakeLock, NfuLock, OverrideEntry, OverrideReason, OverrideSource};
use crate::nix::releases::{LIMIT, Releases};
use crate::policy::{EffectivePolicy, FallbackStep, ManagedPackage, RepoConfig, TargetConfig};
use crate::shared::signal::check_interrupted;

use super::probe::{
    ProbeContext, ProbeOutcome, discover_packages, probe_baseline_packages_in_candidate,
    resolve_effective_policy,
};
use super::{DryRunPlan, EvalDiag, EvalFailureKind, NixToolchainPort, RunEvent, RunObserverPort};

pub(crate) struct CandidateEvalResult {
    pub policy: EffectivePolicy,
    pub packages: Vec<ManagedPackage>,
    pub selected_overrides: BTreeMap<String, OverrideEntry>,
    pub planned_local_builds: Vec<String>,
}

pub(crate) struct EvaluationContext<'a> {
    pub nix: &'a dyn NixToolchainPort,
    pub history: &'a dyn HistoryLedgerPort,
    pub observer: &'a dyn RunObserverPort,
    pub worktree: &'a Path,
    pub config: &'a RepoConfig,
    pub target: &'a TargetConfig,
    pub candidate_flake_lock: &'a FlakeLock,
    pub worktree_lock: NfuLock,
    pub write_lock: &'a dyn Fn(&NfuLock) -> Result<(), EvalDiag>,
    pub discover_baseline: &'a dyn Fn(&EffectivePolicy) -> Result<Vec<ManagedPackage>, EvalDiag>,
    pub dry_run_only: bool,
    pub verbose: bool,
}

pub(crate) fn evaluate_candidate_in_worktree(
    context: EvaluationContext<'_>,
) -> Result<CandidateEvalResult, EvalDiag> {
    let mut worktree_lock = context.worktree_lock.clone();

    // Empty this target's overrides before evaluating any package.
    worktree_lock.set_overrides_for_target(
        &context.target.name,
        context.config.is_multi_target(),
        BTreeMap::new(),
    );
    (context.write_lock)(&worktree_lock)?;

    context
        .nix
        .preflight_target_eval(context.worktree, context.target)
        .map_err(|e| {
            EvalDiag::from_nix(
                e,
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
            e,
            "network error reading policy",
            "local module error reading programs.nfu policy",
            EvalFailureKind::LocalModule,
        )
    })?;

    context
        .candidate_flake_lock
        .root_input_locked(&policy.inputs.primary)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;

    context.observer.emit(RunEvent::Status(&format!(
        "Discovering managed packages for '{}'...",
        context.target.name
    )));
    let steps = policy.fallback.steps();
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
    if !policy.fallback.enable {
        return Ok(CandidateEvalResult {
            policy,
            packages: Vec::new(),
            selected_overrides: BTreeMap::new(),
            planned_local_builds: Vec::new(),
        });
    }
    let mut packages =
        match discover_packages(context.nix, context.worktree, context.target, &policy) {
            Ok(pkgs) => pkgs,
            Err(e) if e.aborts_resolution() => {
                return Err(EvalDiag::from_nix(
                    e,
                    "network error during package discovery",
                    "",
                    EvalFailureKind::LocalModule,
                ));
            }
            Err(candidate_error) => match (context.discover_baseline)(&policy) {
                Ok(base_pkgs) if !base_pkgs.is_empty() => probe_baseline_packages_in_candidate(
                    context.nix,
                    context.worktree,
                    context.target,
                    &base_pkgs,
                )
                .map_err(|e| {
                    EvalDiag::from_nix(
                        e,
                        "network error probing baseline packages",
                        "",
                        EvalFailureKind::LocalModule,
                    )
                })?,
                Err(diag)
                    if matches!(
                        diag.kind,
                        EvalFailureKind::Network | EvalFailureKind::Interrupted
                    ) =>
                {
                    return Err(diag);
                }
                _ => {
                    return Err(EvalDiag::from_nix(
                        candidate_error,
                        "network error during package discovery",
                        "local module error during package discovery",
                        EvalFailureKind::LocalModule,
                    ));
                }
            },
        };

    if packages.is_empty() {
        return Ok(CandidateEvalResult {
            policy,
            packages,
            selected_overrides: BTreeMap::new(),
            planned_local_builds: Vec::new(),
        });
    }

    let candidate_primary_rev = context
        .candidate_flake_lock
        .root_input_rev(&policy.inputs.primary);

    // 5. Single batched dry-run for all evaluable packages on the primary channel.
    context.observer.emit(RunEvent::Status(&format!(
        "Querying binary cache for {} managed package(s)...",
        packages.len()
    )));
    let mut batch_installables = Vec::new();
    for pkg in &packages {
        if pkg.eval_ok {
            let inst = context
                .target
                .target_type
                .pkg_installable(
                    &context.target.attr,
                    context.target.pkgs_attr.as_deref(),
                    &pkg.check_attr,
                )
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
                    e,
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
                            preflight_err,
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
    let raw_built_set: BTreeSet<String> = batch_plan.will_be_built.iter().cloned().collect();
    let has_non_trivial_builds = !non_trivial_batch.is_empty();
    let any_direct_drv_match = packages
        .iter()
        .any(|p| p.eval_ok && !p.drv_path.is_empty() && raw_built_set.contains(&p.drv_path));
    let force_individual_probe =
        batch_failed_eval || (has_non_trivial_builds && !any_direct_drv_match);

    // 6. Per-package selection.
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
    let write_probe_override = |entry: Option<(String, OverrideEntry)>| {
        let mut lock = worktree_lock.clone();
        lock.set_overrides_for_target(
            &context.target.name,
            context.config.is_multi_target(),
            entry.into_iter().collect(),
        );
        (context.write_lock)(&lock)
    };

    let mut releases = Releases::default();
    'packages: for pkg in &mut packages {
        check_interrupted().map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Interrupted))?;

        let inst = context
            .target
            .target_type
            .pkg_installable(
                &context.target.attr,
                context.target.pkgs_attr.as_deref(),
                &pkg.check_attr,
            )
            .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;

        let primary_needs_probe = !pkg.eval_ok
            || force_individual_probe
            || (policy.fallback.order.is_some() && has_non_trivial_builds)
            || (has_non_trivial_builds
                && !pkg.drv_path.is_empty()
                && raw_built_set.contains(&pkg.drv_path))
            || policy.fallback.remote_cache_check;

        if !primary_needs_probe {
            // Fast path: 0 local builds in batched dry-run -> approved on primary!
            if context.verbose {
                context.observer.emit(RunEvent::Verbose(&format!(
                    "[{}] {} available on primary (batch)",
                    context.target.name, pkg.attr
                )));
            }
            continue;
        }

        // Ensure worktree nfu.lock has NO override for this package while probing primary.
        write_probe_override(None)?;

        let primary_outcome = if !pkg.eval_ok {
            ProbeOutcome::Failed {
                reason: OverrideReason::EvalFailure,
                detail: format!("primary ({}) failed evaluation", policy.inputs.primary),
                log: format!(
                    "Package '{}' failed evaluation on primary channel.\n",
                    pkg.attr
                ),
            }
        } else {
            probe.probe_package_candidate(
                &inst,
                pkg,
                &policy.inputs.primary,
                &FallbackStep::Primary,
                None,
            )?
        };

        let (primary_reason, primary_detail, mut failure_log) = match primary_outcome {
            outcome @ (ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild) => {
                record_selected_package(
                    &pkg.attr,
                    &outcome,
                    None,
                    &mut selected_overrides,
                    &mut planned_local_builds,
                );
                continue;
            }
            ProbeOutcome::Failed {
                reason,
                detail,
                log,
            } => {
                context.observer.emit(RunEvent::Status(&format!(
                    "Probing fallback for '{}' ({})...",
                    pkg.attr, detail
                )));
                (reason, detail, log)
            }
        };

        let mut details = vec![primary_detail];
        if context.verbose && !steps.contains(&FallbackStep::Secondary) {
            context
                .observer
                .emit(RunEvent::Verbose("secondary disabled by effective policy"));
        }
        let mut evaluated = BTreeMap::new();
        let mut plans = BTreeMap::new();
        for step in steps.iter().skip(1) {
            let attempts = if matches!(step, FallbackStep::Cache(_)) {
                LIMIT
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
                    match candidate_for_step(&context, &policy, pkg, step, index, &mut releases)? {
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
                    reason: primary_reason.clone(),
                    detail: details.join("; "),
                    candidate_nixpkgs_rev: candidate_primary_rev.clone(),
                });
                write_probe_override(probe_entry.clone().map(|entry| (pkg.attr.clone(), entry)))?;
                let pinned = probe_entry
                    .as_ref()
                    .and_then(|entry| pinned_revision(&entry.source));
                let outcome = if let Some(rev) = pinned {
                    let base = package_installable(context.target, &pkg.attr)?;
                    let result = evaluated.entry(rev.to_owned()).or_insert_with(|| {
                        context
                            .nix
                            .eval_raw(context.worktree, &format!("{base}.passthru.nfuRevision"))
                    });
                    match result {
                        Ok(actual) if actual.trim() == rev => {
                            let plan = plans.entry(rev.to_owned()).or_insert_with(|| {
                                context.nix.dry_run_installables(
                                    context.worktree,
                                    std::slice::from_ref(&inst),
                                )
                            });
                            probe.probe_package_candidate(
                                &inst,
                                pkg,
                                &label,
                                step,
                                Some(plan.clone()),
                            )?
                        }
                        Err(e)
                            if !e.aborts_resolution()
                                && (e.stderr.contains("not found in fallback package set")
                                    || e.stderr.contains("is marked as broken")
                                    || e.stderr.contains(
                                        "is not available on the requested hostPlatform",
                                    )) =>
                        {
                            ProbeOutcome::Failed {
                                reason: OverrideReason::EvalFailure,
                                detail: format!("{label}: package unavailable"),
                                log: e.format_diagnostic(),
                            }
                        }
                        _ => return Err(overlay_failure(&pkg.attr, rev, result.as_ref().err())),
                    }
                } else {
                    probe.probe_package_candidate(&inst, pkg, &label, step, None)?
                };
                match outcome {
                    outcome @ (ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild) => {
                        if context.verbose {
                            context.observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' resolved via {}",
                                pkg.attr, label
                            )));
                        }
                        record_selected_package(
                            &pkg.attr,
                            &outcome,
                            probe_entry,
                            &mut selected_overrides,
                            &mut planned_local_builds,
                        );
                        continue 'packages;
                    }
                    ProbeOutcome::Failed { detail, log, .. } => {
                        if context.verbose {
                            context.observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' failed on {}: {}",
                                pkg.attr, label, detail
                            )));
                        }
                        details.push(detail);
                        failure_log.push_str(&log);
                    }
                }
            }
        }
        return Err(EvalDiag {
            headline: format!("package '{}' failed ({})", pkg.attr, details.join("; ")),
            log: failure_log,
            kind: EvalFailureKind::Other,
        });
    }

    // Write final minimal overrides into the worktree nfu.lock before Step 4 full validation.
    worktree_lock.set_overrides_for_target(
        &context.target.name,
        context.config.is_multi_target(),
        selected_overrides.clone(),
    );
    (context.write_lock)(&worktree_lock)?;

    // Check the combined lock again. Another overlay may have replaced a
    // package after the isolated probe, even with a successful system build.
    for pkg in &mut packages {
        let Some(entry) = selected_overrides.get(&pkg.attr) else {
            continue;
        };
        let base = package_installable(context.target, &pkg.attr)?;
        if let Some(expected) = pinned_revision(&entry.source) {
            let actual = context
                .nix
                .eval_raw(context.worktree, &format!("{base}.passthru.nfuRevision"))
                .map_err(|e| overlay_failure(&pkg.attr, expected, Some(&e)))?;
            if actual.trim() != expected {
                return Err(overlay_failure(&pkg.attr, expected, None));
            }
        }
        match context
            .nix
            .eval_raw(context.worktree, &format!("{base}.version"))
        {
            Ok(version) => pkg.version = version,
            Err(e) if e.aborts_resolution() => {
                return Err(EvalDiag::from_nix(
                    e,
                    "reading package version",
                    "",
                    EvalFailureKind::Other,
                ));
            }
            Err(_) => pkg.version.clear(),
        }
    }
    if context.verbose && steps.iter().any(|s| matches!(s, FallbackStep::Cache(_))) {
        context
            .observer
            .emit(RunEvent::Verbose(&releases.metrics()));
    }
    Ok(CandidateEvalResult {
        policy,
        packages,
        selected_overrides,
        planned_local_builds,
    })
}

fn record_selected_package(
    pkg_attr: &str,
    outcome: &ProbeOutcome,
    override_entry: Option<OverrideEntry>,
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
    if let Some(entry) = override_entry {
        selected_overrides.insert(pkg_attr.to_string(), entry);
    }
}

fn package_installable(target: &TargetConfig, attr: &str) -> Result<String, EvalDiag> {
    target
        .target_type
        .pkg_installable(&target.attr, target.pkgs_attr.as_deref(), attr)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))
}

fn overlay_failure(attr: &str, rev: &str, error: Option<&super::NixFailure>) -> EvalDiag {
    let context = format!("cannot verify '{attr}' at {rev}");
    let message = if error.is_some_and(|e| {
        e.summary.starts_with("error: nfu.lock: override '")
            && e.summary.contains("' has unsupported source 'release'")
    }) {
        format!(
            "{context}. The target flake uses an older nfu library. Update the target flake's nfu input to a revision that supports release overrides"
        )
    } else {
        format!(
            "{context}: check that the target applies nfu.lib.mkOverlay with the candidate lock and matching target"
        )
    };
    match error {
        Some(e) => EvalDiag::from_nix(
            e.clone(),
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
    releases: &mut Releases,
) -> Result<Candidate, EvalDiag> {
    let (source, label) = match step {
        FallbackStep::Primary => unreachable!("primary is always first"),
        FallbackStep::Build => (None, format!("build {}", policy.inputs.primary)),
        FallbackStep::Secondary => {
            let Some(input) = policy.inputs.secondary.as_ref() else {
                return Ok(Candidate::Skip("secondary input is not configured".into()));
            };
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
                    approved_commit: Some(record.approved_commit),
                }),
                label,
            )
        }
        FallbackStep::Cache(_) => {
            let channel =
                releases.description(context.candidate_flake_lock, &policy.inputs.primary);
            if context.verbose && index == 0 {
                context.observer.emit(RunEvent::Verbose(&format!(
                    "[{}] {channel} {} {step}, limit {LIMIT}",
                    pkg.attr, policy.inputs.primary
                )));
            }
            let Some(locked) = releases.source(
                context.candidate_flake_lock,
                &policy.inputs.primary,
                index,
                context.worktree,
            )?
            else {
                let description =
                    releases.description(context.candidate_flake_lock, &policy.inputs.primary);
                return Ok(Candidate::Skip(format!(
                    "{description}: exhausted {index} earlier releases"
                )));
            };
            let label = format!(
                "{channel} {}/{LIMIT} ({}) {step}",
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
