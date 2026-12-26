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
use super::{EvalDiag, EvalFailureKind, NixToolchainPort, RunEvent, RunObserverPort};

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
    let EvaluationContext {
        nix,
        history,
        observer,
        worktree,
        config,
        target,
        candidate_flake_lock,
        mut worktree_lock,
        write_lock,
        discover_baseline,
        dry_run_only,
        verbose,
    } = context;

    // Empty this target's overrides before evaluating any package.
    worktree_lock.set_overrides_for_target(&target.name, config.is_multi_target(), BTreeMap::new());
    write_lock(&worktree_lock)?;

    nix.preflight_target_eval(worktree, target).map_err(|e| {
        EvalDiag::from_nix(
            e,
            "inconclusive network error during evaluation",
            "local module or flake evaluation error",
            EvalFailureKind::LocalModule,
        )
    })?;

    let policy = resolve_effective_policy(nix, worktree, config, target).map_err(|e| {
        EvalDiag::from_nix(
            e,
            "network error reading policy",
            "local module error reading programs.nfu policy",
            EvalFailureKind::LocalModule,
        )
    })?;

    observer.emit(RunEvent::Status(&format!(
        "Discovering managed packages for '{}'...",
        target.name
    )));
    let packages = match discover_packages(nix, worktree, target, &policy) {
        Ok(pkgs) => pkgs,
        Err(e) if e.aborts_resolution() => {
            return Err(EvalDiag::from_nix(
                e,
                "network error during package discovery",
                "",
                EvalFailureKind::LocalModule,
            ));
        }
        Err(candidate_error) => match discover_baseline(&policy) {
            Ok(base_pkgs) if !base_pkgs.is_empty() => probe_baseline_packages_in_candidate(
                nix, worktree, target, &base_pkgs,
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

    let candidate_primary_rev = candidate_flake_lock.root_input_rev(&policy.inputs.primary);

    // 5. Single batched dry-run for all evaluable packages on the primary channel.
    observer.emit(RunEvent::Status(&format!(
        "Querying binary cache for {} managed package(s)...",
        packages.len()
    )));
    let mut batch_installables = Vec::new();
    for pkg in &packages {
        if pkg.eval_ok {
            let inst = target
                .target_type
                .pkg_installable(&target.attr, target.pkgs_attr.as_deref(), &pkg.check_attr)
                .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;
            batch_installables.push(inst);
        }
    }

    let batch_plan = nix
        .dry_run_installables(worktree, &batch_installables)
        .map_err(|e| {
            EvalDiag::from_nix(
                e,
                "network error querying binary cache",
                "dry-run failed on primary channel",
                EvalFailureKind::Other,
            )
        })?;

    let non_trivial_batch = nix.filter_non_trivial_drvs(&batch_plan.will_be_built);
    if verbose {
        observer.emit(RunEvent::Verbose(&format!(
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
    let force_individual_probe = has_non_trivial_builds && !any_direct_drv_match;

    // 6. Per-package 4-step selection waterfall.
    let mut selected_overrides: BTreeMap<String, OverrideEntry> = BTreeMap::new();
    let mut planned_local_builds: Vec<String> = Vec::new();
    let probe = ProbeContext {
        nix,
        wt_path: worktree,
        policy: &policy,
        dry_run_only,
        verbose,
        observer,
    };
    let write_probe_override = |entry: Option<(String, OverrideEntry)>| {
        let mut lock = worktree_lock.clone();
        lock.set_overrides_for_target(
            &target.name,
            config.is_multi_target(),
            entry.into_iter().collect(),
        );
        write_lock(&lock)
    };

    for pkg in &packages {
        check_interrupted().map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Interrupted))?;

        let inst = target
            .target_type
            .pkg_installable(&target.attr, target.pkgs_attr.as_deref(), &pkg.check_attr)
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
            ProbeOutcome::Passed => continue,
            ProbeOutcome::PlannedLocalBuild => {
                planned_local_builds.push(pkg.attr.clone());
                continue;
            }
            ProbeOutcome::Failed {
                reason,
                detail,
                log,
            } => {
                observer.emit(RunEvent::Status(&format!(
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
                ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild => {
                    if verbose {
                        observer.emit(RunEvent::Verbose(&format!(
                            "  -> '{}' resolved via {}",
                            pkg.attr, stable_input
                        )));
                    }
                    selected_overrides.insert(pkg.attr.clone(), probe_entry);
                    continue;
                }
                ProbeOutcome::Failed { detail, log, .. } => {
                    if verbose {
                        observer.emit(RunEvent::Verbose(&format!(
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
            let lkg = history
                .last_working_primary(&target.name, &pkg.attr)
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
                    ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild => {
                        if verbose {
                            observer.emit(RunEvent::Verbose(&format!(
                                "  -> '{}' resolved via last-known-good ({})",
                                pkg.attr,
                                lkg_rec.locked.short_rev()
                            )));
                        }
                        selected_overrides.insert(pkg.attr.clone(), probe_entry);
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
        &target.name,
        config.is_multi_target(),
        selected_overrides.clone(),
    );
    write_lock(&worktree_lock)?;

    Ok(CandidateEvalResult {
        policy,
        packages,
        selected_overrides,
        planned_local_builds,
    })
}
