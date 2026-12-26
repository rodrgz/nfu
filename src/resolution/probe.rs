use std::collections::BTreeSet;
use std::path::Path;

use crate::lockfile::OverrideReason;
use crate::policy::{
    CacheUrl, EffectivePolicy, FallbackStep, ManagedPackage, PackageMode, RepoConfig, TargetConfig,
};
use crate::shared::observer::{RunEvent, RunObserverPort};

use super::{
    BuildProbePort, EvalDiag, EvalFailureKind, NixFailure, NixFailureKind, PackageDiscoveryPort,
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
    pub(super) nix: &'a dyn BuildProbePort,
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
        step: &FallbackStep,
        prior_plan: Option<Result<super::DryRunPlan, NixFailure>>,
    ) -> Result<ProbeOutcome, EvalDiag> {
        let cache = match step {
            FallbackStep::Cache(url) => Some(url),
            FallbackStep::Primary
            | FallbackStep::Build
            | FallbackStep::LastKnownGood
            | FallbackStep::Secondary => None,
        };
        let dry_res = prior_plan.unwrap_or_else(|| {
            self.nix
                .dry_run_installables(self.wt_path, &[installable.to_string()])
        });
        let plan = match dry_res {
            Ok(p) => p,
            Err(e) if e.aborts_resolution() => {
                return Err(EvalDiag::from_nix(
                    &e,
                    &format!(
                        "inconclusive network error querying cache for '{}' ({source_label})",
                        pkg.attr
                    ),
                    "",
                    EvalFailureKind::Other,
                ));
            }
            Err(e) if e.stderr.contains("syntax error,") || e.stderr.contains("The option `") => {
                return Err(EvalDiag::from_nix(
                    &e,
                    "network error evaluating package",
                    "local module error during package evaluation",
                    EvalFailureKind::LocalModule,
                ));
            }
            Err(e) => {
                return Ok(ProbeOutcome::Failed {
                    reason: OverrideReason::EvalFailure,
                    detail: format!("{source_label} failed evaluation ({})", e.summary),
                    log: e.format_diagnostic(),
                });
            }
        };

        let non_trivial_builds = self.nix.filter_non_trivial_drvs(&plan.will_be_built);
        if non_trivial_builds.is_empty() {
            return self.check_remote_caches(installable, pkg, source_label, cache);
        }

        // Non-trivial derivations need to be built locally.
        if self.must_have_binary(step, pkg) {
            let drvs = drv_short_names(&non_trivial_builds, 4);
            return Ok(ProbeOutcome::Failed {
                reason: OverrideReason::CacheMiss,
                detail: format!("{source_label} requires local build ({drvs})"),
                log: format!(
                    "Cache miss for {installable} ({source_label}):\n{}\n",
                    plan.raw_stderr
                ),
            });
        }

        self.try_local_build(installable, pkg, source_label)
    }

    const fn must_have_binary(&self, step: &FallbackStep, pkg: &ManagedPackage) -> bool {
        match step {
            FallbackStep::Cache(_) => true,
            FallbackStep::Build => false,
            FallbackStep::Primary => {
                self.policy.fallback.prefer_binary_cache() && !pkg.allow_local_build
            }
            FallbackStep::Secondary | FallbackStep::LastKnownGood => {
                self.policy.fallback.is_ordered()
                    || (self.policy.fallback.prefer_binary_cache() && !pkg.allow_local_build)
            }
        }
    }

    fn check_remote_caches(
        &self,
        installable: &str,
        pkg: &ManagedPackage,
        source_label: &str,
        cache: Option<&CacheUrl>,
    ) -> Result<ProbeOutcome, EvalDiag> {
        if cache.is_none() && !self.policy.fallback.remote_cache_check() {
            return Ok(ProbeOutcome::Passed);
        }
        let configured_caches = self.policy.fallback.remote_caches();
        let caches = if let Some(url) = cache {
            vec![url.as_str().to_string()]
        } else if configured_caches.is_empty() {
            self.nix.configured_substituters(self.wt_path)
        } else {
            configured_caches.to_vec()
        };
        let display = if let Some(url) = cache {
            url.redacted()
        } else {
            caches
                .iter()
                .map(|url| crate::policy::redacted_cache(url))
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self
            .nix
            .missing_remote_path(self.wt_path, installable, &caches)
        {
            Ok(None) => Ok(ProbeOutcome::Passed),
            Ok(Some(missing)) => Ok(ProbeOutcome::Failed {
                reason: OverrideReason::CacheMiss,
                detail: format!(
                    "{source_label} missing transitive closure on remote caches ({display}): {missing}"
                ),
                log: format!(
                    "Remote cache check failed for {installable} ({source_label}) across [{display}]: {missing}\n"
                ),
            }),
            Err(e) if cache.is_some() || e.aborts_resolution() => Err(EvalDiag::from_nix(
                &e,
                &format!("network error checking remote cache for '{}'", pkg.attr),
                "inconclusive remote cache query",
                EvalFailureKind::Other,
            )),
            Err(e) => Ok(ProbeOutcome::Failed {
                reason: OverrideReason::EvalFailure,
                detail: format!("{source_label} remote cache query failed ({})", e.summary),
                log: e.format_diagnostic(),
            }),
        }
    }

    fn try_local_build(
        &self,
        installable: &str,
        pkg: &ManagedPackage,
        source_label: &str,
    ) -> Result<ProbeOutcome, EvalDiag> {
        // In `nfu plan` (dry-run), skip downloading/compiling large packages locally.
        if self.dry_run_only {
            return Ok(ProbeOutcome::PlannedLocalBuild);
        }

        // Local build is permitted: actually build it with --no-link to prove it succeeds!
        if self.verbose {
            self.observer.emit(RunEvent::Verbose(&format!(
                "Building '{}' ({source_label}) locally...",
                pkg.attr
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
                &e,
                &format!("network error building '{}' ({source_label})", pkg.attr),
                "",
                EvalFailureKind::Other,
            )),
            Err(e) => Ok(ProbeOutcome::Failed {
                reason: OverrideReason::BuildFailure,
                detail: format!("{source_label} local build failed ({})", e.summary),
                log: e.format_diagnostic(),
            }),
        }
    }
}

pub(crate) fn resolve_effective_policy(
    nix: &dyn PackageDiscoveryPort,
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
                stdout: String::new(),
                stderr: msg.clone(),
                summary: msg,
            }
        })
    } else {
        Ok(config.fallback_policy())
    }
}

pub(crate) fn discover_packages(
    nix: &dyn PackageDiscoveryPort,
    wt_path: &Path,
    target: &TargetConfig,
    policy: &EffectivePolicy,
) -> std::result::Result<Vec<ManagedPackage>, NixFailure> {
    if policy.from_nix_module
        && !policy.merged_discovery
        && target.target_type.supports_module_discovery()
    {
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
    nix: &dyn BuildProbePort,
    wt_path: &Path,
    target: &TargetConfig,
    base_pkgs: &[ManagedPackage],
) -> Result<Vec<ManagedPackage>, NixFailure> {
    let mut out = Vec::with_capacity(base_pkgs.len());
    for p in base_pkgs {
        let mut next = p.clone();
        if let Ok(inst) = target.pkg_installable(&p.check_attr) {
            let drv_attr = format!("{inst}.drvPath");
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
    nix: &dyn BuildProbePort,
    wt_path: &Path,
    target: &TargetConfig,
    build_command: Option<&[String]>,
    verbose: bool,
) -> std::result::Result<(), NixFailure> {
    if target.checks {
        nix.flake_check(wt_path, verbose)?;
    }
    let build_inst = target.build_installable();
    nix.build_no_link(wt_path, &build_inst, build_command, verbose)?;
    Ok(())
}

fn drv_short_names(drvs: &[String], max_items: usize) -> String {
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for drv in drvs {
        let base = drv.rsplit('/').next().unwrap_or(drv);
        // Strip 32-char nix store hash + '-' prefix and '.drv' suffix when present.
        let stripped = if base.len() > 33 && base.as_bytes().get(32) == Some(&b'-') {
            base.get(33..).unwrap_or(base)
        } else {
            base
        };
        let clean = stripped.strip_suffix(".drv").unwrap_or(stripped);
        names.insert(clean);
    }
    let mut out = String::new();
    for (idx, name) in names.into_iter().take(max_items).enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(name);
    }
    out
}
