use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::history::HistoryLedgerPort;
use crate::lockfile::{FlakeLock, NfuLock, OverrideEntry, OverrideReason, OverrideSource};
use crate::policy::{EffectivePolicy, ManagedPackage, RepoConfig, TargetConfig};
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
    let mut worktree_lock = context.worktree_lock;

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

    let policy =
        resolve_effective_policy(context.nix, context.worktree, context.config, context.target)
            .map_err(|e| {
                EvalDiag::from_nix(
                    e,
                    "network error reading policy",
                    "local module error reading programs.nfu policy",
                    EvalFailureKind::LocalModule,
                )
            })?;

    context.observer.emit(RunEvent::Status(&format!(
        "Discovering managed packages for '{}'...",
        context.target.name
    )));
    let packages = match discover_packages(context.nix, context.worktree, context.target, &policy) {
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

    if !policy.fallback.enable || packages.is_empty() {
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

    // 6. Per-package 4-step selection waterfall.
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

    for pkg in &packages {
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
            || (has_non_trivial_builds
                && !pkg.drv_path.is_empty()
                && raw_built_set.contains(&pkg.drv_path))
            || policy.fallback.remote_cache_check;

        if !primary_needs_probe {
            // Fast path: 0 local builds in batched dry-run -> approved on primary!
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
            probe.probe_package_candidate(&inst, pkg, &policy.inputs.primary)?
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

        // Fallback Step 3: Stable input
        let mut stable_detail_opt: Option<String> = None;
        if policy.fallback.allow_stable
            && let Some(stable_input) = &policy.inputs.stable
        {
            let probe_entry = OverrideEntry {
                source: OverrideSource::Input {
                    input: stable_input.clone(),
                },
                reason: primary_reason.clone(),
                detail: primary_detail.clone(),
                candidate_nixpkgs_rev: candidate_primary_rev.clone(),
            };
            write_probe_override(Some((pkg.attr.clone(), probe_entry.clone())))?;

            match probe.probe_package_candidate(&inst, pkg, stable_input)? {
                outcome @ (ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild) => {
                    if context.verbose {
                        context.observer.emit(RunEvent::Verbose(&format!(
                            "  -> '{}' resolved via {}",
                            pkg.attr, stable_input
                        )));
                    }
                    record_selected_package(
                        &pkg.attr,
                        &outcome,
                        Some(probe_entry),
                        &mut selected_overrides,
                        &mut planned_local_builds,
                    );
                    continue;
                }
                ProbeOutcome::Failed { detail, log, .. } => {
                    if context.verbose {
                        context.observer.emit(RunEvent::Verbose(&format!(
                            "  -> '{}' failed on {}: {}",
                            pkg.attr, stable_input, detail
                        )));
                    }
                    stable_detail_opt = Some(detail);
                    failure_log.push_str(&log);
                }
            }
        }

        // Fallback Step 4: Last-known-good primary nixpkgs revision for this specific package
        if policy.fallback.allow_last_known_good {
            let lkg = context
                .history
                .last_working_primary(&context.target.name, &pkg.attr)
                .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))?;

            if let Some(lkg_rec) = lkg {
                let combined_detail = match &stable_detail_opt {
                    Some(sd) => format!("{}; {}", primary_detail, sd),
                    None => primary_detail.clone(),
                };
                let probe_entry = OverrideEntry {
                    source: OverrideSource::LastKnownGood {
                        locked: lkg_rec.locked.clone(),
                        approved_commit: Some(lkg_rec.approved_commit.clone()),
                    },
                    reason: primary_reason.clone(),
                    detail: combined_detail,
                    candidate_nixpkgs_rev: candidate_primary_rev.clone(),
                };
                write_probe_override(Some((pkg.attr.clone(), probe_entry.clone())))?;

                match probe.probe_package_candidate(
                    &inst,
                    pkg,
                    &format!("last-known-good ({})", lkg_rec.locked.short_rev()),
                )? {
                    outcome @ (ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild) => {
                        if context.verbose {
                            context.observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' resolved via last-known-good ({})",
                                pkg.attr,
                                lkg_rec.locked.short_rev()
                            )));
                        }
                        record_selected_package(
                            &pkg.attr,
                            &outcome,
                            Some(probe_entry),
                            &mut selected_overrides,
                            &mut planned_local_builds,
                        );
                        continue;
                    }
                    ProbeOutcome::Failed { detail, log, .. } => {
                        failure_log.push_str(&log);
                        return Err(EvalDiag {
                            headline: format!(
                                "package '{}' failed across all sources (primary, stable, and last-known-good {}): {}",
                                pkg.attr,
                                lkg_rec.locked.short_rev(),
                                detail
                            ),
                            log: failure_log,
                            kind: EvalFailureKind::Other,
                        });
                    }
                }
            }
        }

        let stable_note = stable_detail_opt
            .map(|d| format!("; {}", d))
            .unwrap_or_default();
        return Err(EvalDiag {
            headline: format!(
                "package '{}' failed ({}{}) and no validated last-known-good primary revision is available",
                pkg.attr, primary_detail, stable_note
            ),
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
        && !planned_local_builds.iter().any(|attr| attr.as_str() == pkg_attr)
    {
        planned_local_builds.push(pkg_attr.to_string());
    }
    if let Some(entry) = override_entry {
        selected_overrides.insert(pkg_attr.to_string(), entry);
    }
}
