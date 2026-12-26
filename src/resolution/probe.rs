use std::collections::BTreeSet;
use std::path::Path;

use crate::lockfile::OverrideReason;
use crate::policy::{EffectivePolicy, ManagedPackage, PackageMode, RepoConfig, TargetConfig};

use super::{
    EvalDiag, EvalFailureKind, NixFailure, NixFailureKind, NixToolchainPort, RunEvent,
    RunObserverPort,
};

pub(super) enum ProbeOutcome {
    Passed,
    PlannedLocalBuild,
    Failed {
        reason: OverrideReason,
        detail: String,
        log: String,
    },
}

pub(super) struct ProbeContext<'a> {
    pub(super) nix: &'a dyn NixToolchainPort,
    pub(super) wt_path: &'a Path,
    pub(super) policy: &'a EffectivePolicy,
    pub(super) dry_run_only: bool,
    pub(super) verbose: bool,
    pub(super) observer: &'a dyn RunObserverPort,
}

impl ProbeContext<'_> {
    pub(super) fn probe_package_candidate(
        &self,
        installable: &str,
        pkg: &ManagedPackage,
        source_label: &str,
    ) -> Result<ProbeOutcome, EvalDiag> {
        let dry_res = self
            .nix
            .dry_run_installables(self.wt_path, &[installable.to_string()]);
        let plan = match dry_res {
            Ok(p) => p,
            Err(e) if e.aborts_resolution() => {
                return Err(EvalDiag::from_nix(
                    e,
                    &format!(
                        "inconclusive network error querying cache for '{}' ({})",
                        pkg.attr, source_label
                    ),
                    "",
                    EvalFailureKind::Other,
                ));
            }
            Err(e) => {
                return Ok(ProbeOutcome::Failed {
                    reason: OverrideReason::EvalFailure,
                    detail: format!("{} failed evaluation ({})", source_label, e.summary),
                    log: e.format_diagnostic(),
                });
            }
        };

        let non_trivial_builds = self.nix.filter_non_trivial_drvs(&plan.will_be_built);

        if non_trivial_builds.is_empty() {
            if self.policy.fallback.remote_cache_check {
                let caches = if self.policy.fallback.remote_caches.is_empty() {
                    self.nix.configured_substituters(self.wt_path)
                } else {
                    self.policy.fallback.remote_caches.clone()
                };
                match self
                    .nix
                    .remote_caches_have_closure(self.wt_path, installable, &caches)
                {
                    Ok(true) => return Ok(ProbeOutcome::Passed),
                    Ok(false) => {
                        return Ok(ProbeOutcome::Failed {
                            reason: OverrideReason::CacheMiss,
                            detail: format!(
                                "{} missing transitive closure on remote caches ({})",
                                source_label,
                                caches.join(", ")
                            ),
                            log: format!(
                                "Remote cache check failed for {} ({}) across [{}]\n",
                                installable,
                                source_label,
                                caches.join(", ")
                            ),
                        });
                    }
                    Err(e) if e.aborts_resolution() => {
                        return Err(EvalDiag::from_nix(
                            e,
                            &format!("network error checking remote cache for '{}'", pkg.attr),
                            "",
                            EvalFailureKind::Other,
                        ));
                    }
                    Err(e) => {
                        return Ok(ProbeOutcome::Failed {
                            reason: OverrideReason::EvalFailure,
                            detail: format!(
                                "{} remote cache query failed ({})",
                                source_label, e.summary
                            ),
                            log: e.format_diagnostic(),
                        });
                    }
                }
            }
            return Ok(ProbeOutcome::Passed);
        }

        // Non-trivial derivations need to be built locally.
        let must_have_binary = self.policy.fallback.prefer_binary_cache && !pkg.allow_local_build;
        if must_have_binary {
            let drvs = drv_short_names(&non_trivial_builds, 4);
            return Ok(ProbeOutcome::Failed {
                reason: OverrideReason::CacheMiss,
                detail: format!("{} requires local build ({})", source_label, drvs),
                log: format!(
                    "Cache miss for {} ({}):\n{}\n",
                    installable, source_label, plan.raw_stderr
                ),
            });
        }

        // In `nfu plan` (dry-run), skip downloading/compiling large unfree packages locally.
        if self.dry_run_only {
            return Ok(ProbeOutcome::PlannedLocalBuild);
        }

        // Local build is permitted: actually build it with --no-link to prove it succeeds!
        if self.verbose {
            self.observer.emit(RunEvent::Verbose(&format!(
                "Building '{}' ({}) locally (allowLocalBuild = true)...",
                pkg.attr, source_label
            )));
        }
        match self.nix.build_no_link(
            self.wt_path,
            installable,
            self.policy.build_command.as_deref(),
            self.verbose,
        ) {
            Ok(()) => Ok(ProbeOutcome::Passed),
            Err(e) if e.aborts_resolution() => Err(EvalDiag::from_nix(
                e,
                &format!("network error building '{}' ({})", pkg.attr, source_label),
                "",
                EvalFailureKind::Other,
            )),
            Err(e) => Ok(ProbeOutcome::Failed {
                reason: OverrideReason::BuildFailure,
                detail: format!("{} local build failed ({})", source_label, e.summary),
                log: e.format_diagnostic(),
            }),
        }
    }
}
pub(crate) fn resolve_effective_policy(
    nix: &dyn NixToolchainPort,
    wt_path: &Path,
    config: &RepoConfig,
    target: &TargetConfig,
) -> std::result::Result<EffectivePolicy, NixFailure> {
    if let Some(spec_json) = nix.try_eval_module_spec(wt_path, target)? {
        EffectivePolicy::from_nix_spec(&spec_json, config).map_err(|e| {
            let msg = e.to_string();
            NixFailure {
                kind: NixFailureKind::EvalOrBuildFailure,
                command: "parse programs.nfu._internal.spec".to_string(),
                exit_code: Some(0),
                stdout: spec_json.to_string(),
                stderr: msg.clone(),
                summary: msg,
            }
        })
    } else {
        Ok(config.fallback_policy())
    }
}

pub(crate) fn discover_packages(
    nix: &dyn NixToolchainPort,
    wt_path: &Path,
    target: &TargetConfig,
    policy: &EffectivePolicy,
) -> std::result::Result<Vec<ManagedPackage>, NixFailure> {
    if policy.from_nix_module && target.target_type.supports_module_discovery() {
        nix.discover_packages_via_module(wt_path, target)
    } else if policy.packages.mode == PackageMode::Auto {
        if target.target_type.supports_module_discovery() {
            nix.discover_packages_auto_standalone(
                wt_path,
                target,
                &policy.inputs.primary,
                &policy.packages,
            )
        } else {
            Err(NixFailure {
                kind: NixFailureKind::EvalOrBuildFailure,
                command: "discover_packages".to_string(),
                exit_code: None,
                stdout: String::new(),
                stderr: "packages.mode = \"auto\" is only supported for nixos, darwin, and home-manager targets; set mode = \"explicit\" with packages.include for flake-attr targets".to_string(),
                summary: "packages.mode = \"auto\" is not supported for flake-attr targets".to_string(),
            })
        }
    } else {
        nix.resolve_explicit_packages(wt_path, target, &policy.packages)
    }
}

pub(super) fn probe_baseline_packages_in_candidate(
    nix: &dyn NixToolchainPort,
    wt_path: &Path,
    target: &TargetConfig,
    base_pkgs: &[ManagedPackage],
) -> Result<Vec<ManagedPackage>, NixFailure> {
    let mut out = Vec::with_capacity(base_pkgs.len());
    for p in base_pkgs {
        let mut next = p.clone();
        if let Ok(inst) = target.target_type.pkg_installable(
            &target.attr,
            target.pkgs_attr.as_deref(),
            &p.check_attr,
        ) {
            let drv_attr = format!("{}.drvPath", inst);
            match nix.eval_raw(wt_path, &drv_attr) {
                Ok(drv) => {
                    next.eval_ok = true;
                    next.drv_path = drv;
                }
                Err(e) if e.aborts_resolution() => return Err(e),
                Err(_) => {
                    next.eval_ok = false;
                    next.drv_path = String::new();
                }
            }
        }
        out.push(next);
    }
    Ok(out)
}

pub(crate) fn run_full_validation(
    nix: &dyn NixToolchainPort,
    wt_path: &Path,
    target: &TargetConfig,
    build_command: Option<&[String]>,
    verbose: bool,
) -> std::result::Result<(), NixFailure> {
    if target.checks {
        nix.flake_check(wt_path, verbose)?;
    }
    let build_inst = target.target_type.build_installable(&target.attr);
    nix.build_no_link(wt_path, &build_inst, build_command, verbose)?;
    Ok(())
}

fn drv_short_names(drvs: &[String], max_items: usize) -> String {
    let mut names = BTreeSet::new();
    for drv in drvs {
        let base = drv.rsplit('/').next().unwrap_or(drv);
        // Strip 32-char nix store hash + '-' prefix and '.drv' suffix when present.
        let stripped = if base.len() > 33 && base.as_bytes()[32] == b'-' {
            &base[33..]
        } else {
            base
        };
        let clean = stripped.strip_suffix(".drv").unwrap_or(stripped);
        names.insert(clean.to_string());
    }
    let collected: Vec<String> = names.into_iter().take(max_items).collect();
    collected.join(", ")
}
