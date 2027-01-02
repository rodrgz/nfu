use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::lockfile::{FlakeLock, LockfileError, OverrideEntry, OverrideReason, OverrideSource};
use crate::policy::{
    CacheUrl, DiscoveredPackages, EffectivePolicy, FallbackStep, ManagedPackage, PackageMode,
    PackagesConfig, PolicyError, TargetConfig, TargetType,
};

use crate::shared::failure::FailureKind;

use super::{
    BuildProbePort, CandidateEvalResult, EvalDiag, Evaluated, Inspection, NixFailure,
    NixFailureKind, NixToolchainPort, PackageDiscoveryPort, PackageQuery,
};

/// How a package that nfu accepts gets into the store.
#[derive(Clone, Copy)]
pub(super) enum Accepted {
    Binary,
    LocalBuild,
}

pub(super) enum ProbeOutcome {
    Accepted(Accepted),
    Failed {
        reason: OverrideReason,
        /// Goes into the override lock, so it holds nothing that Nix printed.
        detail: String,
        /// What Nix named, for the terminal.
        cause: Option<String>,
        log: String,
    },
}

pub(super) struct ProbeContext<'a> {
    pub(super) nix: &'a dyn BuildProbePort,
    pub(super) wt_path: &'a Path,
}

impl ProbeContext<'_> {
    pub(super) fn probe_package_candidate(
        &self,
        installables: &[String],
        pkg: &ManagedPackage,
        source_label: &str,
        // `None` for the primary package.
        step: Option<&FallbackStep>,
        prior_plan: Option<Result<super::DryRunPlan, NixFailure>>,
    ) -> Result<ProbeOutcome, EvalDiag> {
        let cache = match step {
            Some(FallbackStep::Cache(url)) => Some(url),
            None
            | Some(FallbackStep::Build | FallbackStep::LastKnownGood | FallbackStep::Secondary) => {
                None
            }
        };
        let dry_res =
            prior_plan.unwrap_or_else(|| self.nix.dry_run_installables(self.wt_path, installables));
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
                    FailureKind::Failure,
                ));
            }
            // The package evaluates, so a failing dry run says nothing about
            // it and must not choose a fallback.
            Err(e) => {
                return Err(EvalDiag::from_nix(
                    &e,
                    "",
                    &format!(
                        "'{}' evaluates on {source_label}, but its dry-run failed",
                        pkg.attr
                    ),
                    FailureKind::Machine,
                ));
            }
        };

        let non_trivial_builds;
        let required_builds = if matches!(step, None | Some(FallbackStep::Build)) {
            non_trivial_builds = self.nix.filter_non_trivial_drvs(&plan.will_be_built);
            &non_trivial_builds
        } else {
            &plan.will_be_built
        };
        if required_builds.is_empty() {
            return self.check_remote_caches(installables, pkg, source_label, cache);
        }

        if must_have_binary(step, pkg) {
            let drvs = drv_short_names(required_builds, 4);
            if let Some(url) = cache {
                let display = url.redacted();
                let safe_stderr = url.redact_in(&plan.raw_stderr);
                return Ok(ProbeOutcome::Failed {
                    reason: OverrideReason::CacheMiss,
                    detail: format!(
                        "{source_label} requires local build; skipped remote cache query ({display})"
                    ),
                    cause: Some(drvs),
                    log: format!(
                        "Local build required for {} ({source_label}); skipped remote cache query ({display}):\n{safe_stderr}\n",
                        installables.join(", ")
                    ),
                });
            }
            return Ok(ProbeOutcome::Failed {
                reason: OverrideReason::CacheMiss,
                detail: format!("{source_label} requires local build"),
                cause: Some(drvs),
                log: format!(
                    "Cache miss for {} ({source_label}):\n{}\n",
                    installables.join(", "),
                    plan.raw_stderr
                ),
            });
        }

        Ok(ProbeOutcome::Accepted(Accepted::LocalBuild))
    }

    fn check_remote_caches(
        &self,
        installables: &[String],
        pkg: &ManagedPackage,
        source_label: &str,
        cache: Option<&CacheUrl>,
    ) -> Result<ProbeOutcome, EvalDiag> {
        let Some(url) = cache else {
            return Ok(ProbeOutcome::Accepted(Accepted::Binary));
        };
        let display = url.redacted();
        for installable in installables {
            match self.nix.missing_remote_path(self.wt_path, installable, url) {
                Ok(None) => {}
                Ok(Some(missing)) => {
                    let safe_missing = url.redact_in(&missing);
                    return Ok(ProbeOutcome::Failed {
                        reason: OverrideReason::CacheMiss,
                        detail: format!(
                            "{source_label} missing transitive closure on remote cache ({display})"
                        ),
                        cause: Some(safe_missing.clone()),
                        log: format!(
                            "Remote cache check failed for {installable} ({source_label}) across [{display}]: {safe_missing}\n"
                        ),
                    });
                }
                Err(e) => {
                    return Err(EvalDiag::from_nix(
                        &e,
                        &format!("network error checking remote cache for '{}'", pkg.attr),
                        "inconclusive remote cache query",
                        FailureKind::Failure,
                    ));
                }
            }
        }
        Ok(ProbeOutcome::Accepted(Accepted::Binary))
    }
}

const fn must_have_binary(step: Option<&FallbackStep>, pkg: &ManagedPackage) -> bool {
    match step {
        None => !pkg.allow_local_build,
        Some(FallbackStep::Build) => false,
        Some(FallbackStep::Cache(_) | FallbackStep::Secondary | FallbackStep::LastKnownGood) => {
            true
        }
    }
}

pub(crate) fn verify_primary_input_locked(
    target: &TargetConfig,
    policy: &EffectivePolicy,
    flake_lock: &FlakeLock,
) -> std::result::Result<(), LockfileError> {
    let manages_packages = target.target_type != TargetType::FlakeAttr
        || policy.packages.mode != PackageMode::Explicit
        || !policy.packages.include.is_empty();
    if manages_packages {
        flake_lock.root_input_locked(&policy.inputs.primary)?;
    }
    Ok(())
}

pub(super) fn package_probe_installables(
    target: &TargetConfig,
    pkg: &ManagedPackage,
) -> std::result::Result<Vec<String>, PolicyError> {
    let base = target.pkg_installable(&pkg.attr)?;
    if pkg.check_attr == pkg.attr {
        Ok(vec![base])
    } else {
        let check = target.pkg_installable(&pkg.check_attr)?;
        Ok(vec![base, check])
    }
}

/// The policy of a target, from its one source: the module when the target
/// enables it, and else its entry in `nfu.targets`.
pub(crate) fn resolve_effective_policy(
    nix: &dyn PackageDiscoveryPort,
    wt_path: &Path,
    target: &TargetConfig,
) -> std::result::Result<EffectivePolicy, NixFailure> {
    let Some(spec_json) = nix.try_eval_module_spec(wt_path, target)? else {
        return Ok(target.entry_policy());
    };
    if !target.entry.keys.is_empty() {
        let name = &target.name;
        let keys = target.entry.keys.join(", ");
        return Err(NixFailure::validation(
            "read the policy of the target",
            format!(
                "target '{name}' has a policy in two places: its configuration enables programs.nfu, and nfu.targets.{name} in flake.nix sets {keys}. Remove {keys} from nfu.targets.{name}, or set programs.nfu.enable = false in the configuration"
            ),
        ));
    }
    EffectivePolicy::from_nix_spec(&spec_json, &target.name).map_err(|e| {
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
}

pub(crate) fn discover_packages(
    nix: &dyn PackageDiscoveryPort,
    wt_path: &Path,
    target: &TargetConfig,
    policy: &EffectivePolicy,
) -> std::result::Result<DiscoveredPackages, NixFailure> {
    if policy.packages.mode == PackageMode::Auto {
        if target.target_type.supports_module_discovery() {
            nix.discover_packages_auto_standalone(
                wt_path,
                target,
                &policy.inputs.primary,
                &policy.packages,
            )
            .map_err(|error| with_way_out(nix, wt_path, target, error))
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
        Ok(DiscoveredPackages {
            packages: resolve_explicit(nix, wt_path, target, &policy.packages, &BTreeMap::new())?,
            unresolved: Vec::new(),
        })
    }
}

/// Automatic discovery can't tell which package fails, so it stops and says how
/// to go on. That only helps when the package set itself evaluates.
fn with_way_out(
    nix: &dyn PackageDiscoveryPort,
    cwd: &Path,
    target: &TargetConfig,
    mut error: NixFailure,
) -> NixFailure {
    if error.aborts_resolution() {
        return error;
    }
    match nix.check_package_set(cwd, target) {
        Ok(()) => error.summary.push_str(WAY_OUT),
        Err(check) if check.aborts_resolution() => return undecided(check, &error),
        Err(_) => (),
    }
    error
}

/// The failure of a check that was to explain `unexplained`. It says nothing
/// about the packages, so neither does the run.
fn undecided(mut check: NixFailure, unexplained: &NixFailure) -> NixFailure {
    check.summary = format!(
        "{}, while looking for the cause of: {}",
        check.summary, unexplained.summary
    );
    check
}

const WAY_OUT: &str = "; if one of the packages does not evaluate, fix it, or set packages.mode = \"explicit\" \
                       and list the packages in packages.include, so that nfu can find it and use a fallback";

/// A package that discovery can't name is usually one that fails to evaluate,
/// and only the whole target still says which one.
fn unidentified(
    nix: &dyn PackageDiscoveryPort,
    cwd: &Path,
    target: &TargetConfig,
    mut failure: NixFailure,
) -> NixFailure {
    match nix.check_target(cwd, target) {
        Err(error) if error.aborts_resolution() => return undecided(error, &failure),
        Err(error) => {
            failure.summary = format!("{}: {}", failure.summary, error.summary);
            failure.stderr = error.stderr;
        }
        Ok(()) => {}
    }
    failure.summary.push_str(WAY_OUT);
    failure
}

/// Explicit discovery. A type error in one package fails the whole evaluation,
/// so when the package set itself evaluates, halve the list to find the ones
/// that fail and report them as not evaluating.
fn resolve_explicit(
    nix: &dyn PackageDiscoveryPort,
    cwd: &Path,
    target: &TargetConfig,
    packages: &PackagesConfig,
    checks: &BTreeMap<String, String>,
) -> Result<Vec<ManagedPackage>, NixFailure> {
    let resolve = |include: &[String], unevaluable: &[String]| {
        let packages = PackagesConfig {
            include: include.to_vec(),
            ..packages.clone()
        };
        nix.resolve_explicit_packages(cwd, target, &packages, checks, unevaluable)
    };
    let error = match resolve(&packages.include, &[]) {
        Err(error) if !error.aborts_resolution() => error,
        result => return result,
    };
    if let Err(set_error) = nix.check_package_set(cwd, target) {
        return Err(if set_error.aborts_resolution() {
            set_error
        } else {
            error
        });
    }

    let mut unevaluable = Vec::new();
    // Each group is known to fail as a whole.
    let mut failing = vec![packages.include.clone()];
    while let Some(group) = failing.pop() {
        if let [only] = group.as_slice() {
            unevaluable.push(only.clone());
            continue;
        }
        let (left, right) = group.split_at(group.len() / 2);
        for half in [left, right] {
            match resolve(half, &[]) {
                Ok(_) => {}
                Err(error) if error.aborts_resolution() => return Err(error),
                Err(_) => failing.push(half.to_vec()),
            }
        }
    }
    resolve(&packages.include, &unevaluable)
}

pub(super) fn recover_discovery(
    nix: &dyn PackageDiscoveryPort,
    cwd: &Path,
    target: &TargetConfig,
    policy: &PackagesConfig,
    report: &mut DiscoveredPackages,
    mut required: BTreeMap<String, Option<String>>,
) -> Result<(), NixFailure> {
    let mut reported_checks = BTreeMap::new();
    for issue in &report.unresolved {
        let unresolved = |cause: &str| {
            NixFailure::validation(
                "recover package discovery",
                format!("{}: {cause}", issue.describe(&target.name)),
            )
        };
        let attr = issue.attr.as_ref().ok_or_else(|| {
            unidentified(nix, cwd, target, unresolved("package identity is unknown"))
        })?;
        let check = required.entry(attr.clone()).or_default();
        if policy
            .policy
            .get(attr)
            .is_some_and(|entry| entry.check_attr.is_some())
        {
            // The explicit policy takes precedence over discovery hints.
            continue;
        }
        let listed = report.packages.iter().find(|package| &package.attr == attr);
        if let Some(candidate) = &issue.check_attr {
            let previous = reported_checks
                .insert(attr, candidate)
                .or_else(|| listed.map(|pkg| &pkg.check_attr));
            if let Some(other) = previous.filter(|other| *other != candidate && *other != attr) {
                if candidate != attr {
                    return Err(unresolved("conflicting check attributes"));
                }
                reported_checks.insert(attr, other);
                *check = Some(other.clone());
            } else {
                *check = Some(candidate.clone());
            }
        } else if let Some(pkg) = listed.filter(|_| !policy.include.contains(attr)) {
            *check = Some(pkg.check_attr.clone());
        }
    }
    for issue in &report.unresolved {
        if let Some(attr) = &issue.attr
            && required[attr].is_none()
            && !policy.include.contains(attr)
            && !policy
                .policy
                .get(attr)
                .is_some_and(|entry| entry.check_attr.is_some())
        {
            return Err(NixFailure::validation(
                "recover package discovery",
                format!(
                    "{}: check attribute is unknown",
                    issue.describe(&target.name)
                ),
            ));
        }
    }
    if required.is_empty() {
        return Ok(());
    }

    let mut recovery_policy = policy.clone();
    recovery_policy.include = required.keys().cloned().collect();
    let checks = required
        .into_iter()
        .filter_map(|(attr, check)| check.map(|check| (attr, check)))
        .collect();
    let recovered =
        resolve_explicit(nix, cwd, target, &recovery_policy, &checks).map_err(|error| {
            let context = report.unresolved.first().map_or_else(
                || format!("resolve locked packages for target '{}'", target.name),
                |issue| issue.describe(&target.name),
            );
            error.with_context(&context)
        })?;

    for attr in &recovery_policy.include {
        if !recovered.iter().any(|package| &package.attr == attr) {
            return Err(NixFailure::validation(
                "recover package discovery",
                format!(
                    "target '{}' could not resolve package '{attr}' for discovery coverage",
                    target.name
                ),
            ));
        }
    }
    report
        .packages
        .retain(|package| !recovery_policy.include.contains(&package.attr));
    report.packages.extend(
        recovered
            .into_iter()
            .filter(|pkg| recovery_policy.include.contains(&pkg.attr)),
    );
    report.packages.sort_by(|a, b| a.attr.cmp(&b.attr));
    Ok(())
}

pub(crate) struct LockedPackages<'a> {
    pub(crate) cwd: &'a Path,
    pub(crate) temporary_roots: &'a Path,
    pub(crate) target: &'a TargetConfig,
    pub(crate) policy: &'a EffectivePolicy,
    pub(crate) flake_lock: &'a FlakeLock,
    pub(crate) overrides: &'a BTreeMap<String, OverrideEntry>,
    pub(crate) verbose: bool,
}

/// Whether `build` accepts a local build of this package when it has no
/// override.
fn may_build_locally(policy: &EffectivePolicy, package: &ManagedPackage) -> bool {
    !policy.fallback.enable
        || package.allow_local_build
        || policy.fallback_steps().contains(&FallbackStep::Build)
}

/// Fails when a package that `build` requires as a binary would be built with
/// all overrides applied. Each package is probed alone before that, so only
/// this check sees an override that changes the packages depending on it.
///
/// The lock in `cwd` must hold the selected overrides.
pub(crate) fn verify_combined_binaries(
    nix: &dyn BuildProbePort,
    cwd: &Path,
    target: &TargetConfig,
    eval: &CandidateEvalResult,
) -> Result<(), EvalDiag> {
    let overrides = &eval.selected_overrides;
    if overrides.is_empty() {
        return Ok(());
    }
    let nix_error = |error: NixFailure| {
        EvalDiag::from_nix(
            &error,
            "network error checking the packages with the overrides applied",
            "could not check the packages with the overrides applied",
            FailureKind::Failure,
        )
    };
    let installables = |package: &ManagedPackage| {
        package_probe_installables(target, package)
            .map_err(|error| EvalDiag::from_error(error, FailureKind::Failure))
    };
    let local_builds = |installables: &[String]| {
        let plan = nix
            .dry_run_installables(cwd, installables)
            .map_err(nix_error)?;
        let builds = nix.filter_non_trivial_drvs(&plan.will_be_built);
        Ok::<_, EvalDiag>((builds, plan.raw_stderr))
    };

    let required: Vec<_> = eval
        .packages
        .iter()
        .filter(|package| {
            overrides.contains_key(&package.attr) || !may_build_locally(&eval.policy, package)
        })
        .collect();
    let mut batch = Vec::new();
    for package in &required {
        batch.extend(installables(package)?);
    }
    if local_builds(&batch)?.0.is_empty() {
        return Ok(());
    }

    // Only a failure needs to know which package it is.
    for package in required {
        let own = installables(package)?;
        let (builds, log) = local_builds(&own)?;
        if builds.is_empty() {
            continue;
        }
        let drv_path = |installable: &String| {
            nix.eval_raw(cwd, &format!("{installable}.drvPath"))
                .map(|path| path.trim().to_owned())
                .map_err(nix_error)
        };
        let mut causes: Vec<&String> = overrides.keys().collect();
        let mut one_of = "";
        if causes.len() > 1 {
            let dependents = own.iter().map(drv_path).collect::<Result<Vec<_>, _>>()?;
            let mut used = Vec::new();
            for attr in overrides.keys() {
                let installable = target
                    .pkg_installable(attr)
                    .map_err(|error| EvalDiag::from_error(error, FailureKind::Failure))?;
                let dependency = [drv_path(&installable)?];
                if !nix
                    .affected_package_drvs(&dependents, &dependency)
                    .is_empty()
                {
                    used.push(attr);
                }
            }
            // The port also reports what it cannot prove, so an answer that
            // names every override or none says nothing.
            if used.is_empty() || used.len() == causes.len() {
                one_of = "at least one of ";
            } else {
                causes = used;
            }
        }
        let named = causes
            .iter()
            .map(|attr| {
                let source = overrides
                    .get(*attr)
                    .map(|entry| entry.source.display_label())
                    .unwrap_or_default();
                format!("'{attr}' ({source})")
            })
            .collect::<Vec<_>>()
            .join(", ");
        let (noun, other) = match causes.as_slice() {
            [only] if **only == package.attr => ("the override of", String::new()),
            [only] => ("the override of", format!(" or '{only}'")),
            _ => ("the overrides of", " or the overridden package".to_owned()),
        };
        // A local build of the primary helps only a package that could use it.
        let allow = match overrides.get(&package.attr) {
            Some(entry) => entry.reason == OverrideReason::CacheMiss && !package.allow_local_build,
            None => true,
        };
        let allow = if allow {
            format!("set allowLocalBuild for '{}', or ", package.attr)
        } else {
            String::new()
        };
        let headline = format!(
            "package '{attr}' would need a local build with {one_of}{noun} {named} applied ({drvs}); {allow}stop managing '{attr}'{other}",
            attr = package.attr,
            drvs = drv_short_names(&builds, 4),
        );
        return Err(EvalDiag {
            log: format!("{headline}\n{log}"),
            headline,
            kind: FailureKind::NoAcceptableSource,
        });
    }
    Ok(())
}

pub(crate) fn validate_locked_packages(
    nix: &dyn NixToolchainPort,
    context: LockedPackages<'_>,
) -> Result<Vec<ManagedPackage>, NixFailure> {
    let mut selected = context.policy.clone();
    if !selected.fallback.enable {
        selected.packages.mode = PackageMode::Explicit;
    }
    let mut report =
        discover_packages(nix, context.cwd, context.target, &selected).map_err(|error| {
            error.with_context(&format!(
                "discover packages for target '{}'",
                context.target.name
            ))
        })?;
    let missing_overrides = context
        .overrides
        .keys()
        .filter(|attr| !report.packages.iter().any(|package| &package.attr == *attr))
        .map(|attr| (attr.clone(), None))
        .collect();
    recover_discovery(
        nix,
        context.cwd,
        context.target,
        &selected.packages,
        &mut report,
        missing_overrides,
    )?;
    let DiscoveredPackages {
        mut packages,
        unresolved,
    } = report;
    for issue in &unresolved {
        if packages
            .iter()
            .any(|package| issue.attr.as_ref() == Some(&package.attr) && !package.eval_ok)
        {
            return Err(NixFailure::validation(
                "verify package discovery coverage",
                format!(
                    "{}: package evaluation failed on the locked pair",
                    issue.describe(&context.target.name)
                ),
            ));
        }
    }

    verify_overrides(
        nix,
        context.cwd,
        context.flake_lock,
        context.target,
        &mut packages,
        context.overrides,
    )?;

    for (index, package) in packages.iter_mut().enumerate() {
        let entry = context.overrides.get(&package.attr);
        let binary_only = entry.is_some() || !may_build_locally(context.policy, package);
        let label = format!("package '{}'", package.attr);
        let installables =
            package_probe_installables(context.target, package).map_err(|error| {
                NixFailure::validation("assemble locked package installable", error.to_string())
            })?;

        let root_link = context.temporary_roots.join(format!("package-{index}"));
        if binary_only {
            // Discovery says whether the primary package evaluates at all.
            let evaluates_on_primary = entry.is_none() && package.eval_ok;
            realize_locked_binary(
                nix,
                &context,
                index,
                &installables,
                entry,
                evaluates_on_primary,
                &label,
            )?;
        } else if context.policy.packages.include.contains(&package.attr)
            || package.check_attr != package.attr
            || unresolved
                .iter()
                .any(|issue| issue.attr.as_ref() == Some(&package.attr))
        {
            nix.realize_packages(
                context.cwd,
                &installables,
                &root_link,
                false,
                context.verbose,
            )
            .map_err(|error| error.with_context(&format!("realization failed for {label}")))?;
        }
        package.eval_ok = true;
    }
    Ok(packages)
}

pub(super) struct ProvenanceMarker<'a> {
    pub(super) attr: &'static str,
    pub(super) expected: &'a str,
}

pub(super) fn provenance_marker(
    source: &OverrideSource,
) -> Result<ProvenanceMarker<'_>, NixFailure> {
    match source {
        OverrideSource::Input { input } => Ok(ProvenanceMarker {
            attr: "nfuInput",
            expected: input,
        }),
        OverrideSource::Release { locked } | OverrideSource::LastKnownGood { locked, .. } => {
            if let Some(rev) = locked.rev() {
                Ok(ProvenanceMarker {
                    attr: "nfuRevision",
                    expected: rev,
                })
            } else if let Some(nar_hash) = locked.nar_hash() {
                Ok(ProvenanceMarker {
                    attr: "nfuNarHash",
                    expected: nar_hash,
                })
            } else {
                Err(NixFailure::validation(
                    "verify locked package provenance",
                    "locked override is missing both 'rev' and 'narHash'",
                ))
            }
        }
    }
}

impl PackageQuery {
    pub(super) fn of(package: &ManagedPackage) -> Self {
        Self {
            attr: package.attr.clone(),
            check_attr: package.check_attr.clone(),
        }
    }
}

impl Evaluated {
    pub(super) fn marker(&self, name: &str) -> &str {
        match name {
            "nfuInput" => &self.nfu_input,
            "nfuRevision" => &self.nfu_revision,
            _ => &self.nfu_nar_hash,
        }
    }
}

/// What Nix says about an attribute that did not evaluate, because `tryEval`
/// keeps no message.
pub(super) fn evaluation_error(
    nix: &dyn BuildProbePort,
    cwd: &Path,
    target: &TargetConfig,
    attr: &str,
) -> Result<Option<NixFailure>, NixFailure> {
    match nix.eval_package(cwd, target, attr) {
        Ok(()) => Ok(None),
        Err(error) if error.aborts_resolution() => Err(error),
        Err(error) => Ok(Some(error)),
    }
}

pub(super) fn overlay_missing(label: &str, expected: &str) -> String {
    format!(
        "cannot verify {label} at {expected}; check that the target applies nfu.lib.mkOverlay with the candidate lock and matching target"
    )
}

/// Checks, with one evaluation, that every overridden package comes from the
/// source its override names, and updates their versions.
pub(super) fn verify_overrides(
    nix: &dyn BuildProbePort,
    cwd: &Path,
    flake_lock: &FlakeLock,
    target: &TargetConfig,
    packages: &mut [ManagedPackage],
    overrides: &BTreeMap<String, OverrideEntry>,
) -> Result<(), NixFailure> {
    let overridden: Vec<_> = packages
        .iter_mut()
        .filter_map(|package| Some((&overrides.get(&package.attr)?.source, package)))
        .collect();
    for (source, package) in &overridden {
        if let OverrideSource::Input { input } = source {
            flake_lock.root_input_locked(input).map_err(|error| {
                NixFailure::validation(
                    "resolve locked override input",
                    format!("package '{}' selects input '{input}': {error}. Run nfu update to prepare the lock pair", package.attr),
                )
            })?;
        }
    }
    if overridden.is_empty() {
        return Ok(());
    }

    let queries: Vec<_> = overridden
        .iter()
        .map(|(_, package)| PackageQuery::of(package))
        .collect();
    let found = nix
        .inspect_packages(cwd, target, &queries)
        .map_err(|error| {
            if error.aborts_resolution() {
                return error;
            }
            let names: Vec<&str> = queries.iter().map(|query| query.attr.as_str()).collect();
            error.with_context(&format!(
                "cannot verify the override(s) of {}",
                names.join(", ")
            ))
        })?;
    for (inspection, (source, package)) in found.into_iter().zip(overridden) {
        let label = format!("'{}'", package.attr);
        let marker = provenance_marker(source)?;
        let unproven = || {
            NixFailure::validation(
                "verify locked package provenance",
                overlay_missing(&label, marker.expected),
            )
        };
        match inspection {
            Inspection::Evaluated(found) if found.marker(marker.attr) == marker.expected => {
                package.version = found.version;
            }
            Inspection::Evaluated(_) => return Err(unproven()),
            Inspection::Failed { attr } => {
                return Err(evaluation_error(nix, cwd, target, &attr)?.map_or_else(
                    unproven,
                    |error| {
                        error.with_context(&format!(
                            "cannot verify {label} from {}",
                            source.display_label()
                        ))
                    },
                ));
            }
        }
    }
    Ok(())
}

fn realize_locked_binary(
    nix: &dyn NixToolchainPort,
    context: &LockedPackages<'_>,
    index: usize,
    installables: &[String],
    entry: Option<&OverrideEntry>,
    evaluates_on_primary: bool,
    label: &str,
) -> Result<(), NixFailure> {
    let plan = nix
        .dry_run_installables(context.cwd, installables)
        .map_err(|mut error| {
            if evaluates_on_primary && error.kind == NixFailureKind::EvalOrBuildFailure {
                error.kind = NixFailureKind::PrimaryDryRun;
            }
            error.with_context(&format!("could not check binary availability for {label}"))
        })?;
    let builds = if entry.is_some() {
        plan.will_be_built.clone()
    } else {
        nix.filter_non_trivial_drvs(&plan.will_be_built)
    };
    if !builds.is_empty() {
        let source = entry.map_or_else(|| "primary".into(), |entry| entry.source.display_label());
        let reason = format!(
            "binary required for {label} from {source}, but a cache miss requires local builds ({})",
            drv_short_names(&builds, 4)
        );
        let mut error = NixFailure::validation("nix build --dry-run", reason);
        error.kind = NixFailureKind::MissingBinary;
        error.stderr = plan.raw_stderr;
        return Err(error);
    }
    if !plan.will_be_built.is_empty() {
        if !plan.will_be_fetched.is_empty() {
            nix.realize_packages(
                context.cwd,
                &plan.will_be_fetched,
                &context.temporary_roots.join(format!("fetched-{index}")),
                true,
                context.verbose,
            )
            .map_err(|error| {
                error.with_context(&format!(
                    "substitute-only dependency realization failed for {label}"
                ))
            })?;
        }
        let trivial_drvs = plan
            .will_be_built
            .iter()
            .map(|drv| format!("{drv}^*"))
            .collect::<Vec<_>>();
        nix.realize_packages(
            context.cwd,
            &trivial_drvs,
            &context.temporary_roots.join(format!("trivial-{index}")),
            false,
            context.verbose,
        )
        .map_err(|error| {
            error.with_context(&format!(
                "trivial derivation realization failed for {label}"
            ))
        })?;
    }
    // Realizing opaque store paths guarantees that missing substitutes
    // cannot trigger a derivation build. Without them, as for a derivation whose
    // outputs are content-addressed, the adapter still disables builders and
    // fallback for the installables.
    let binaries = plan.output_paths.as_deref().unwrap_or(installables);
    nix.realize_packages(
        context.cwd,
        binaries,
        &context.temporary_roots.join(format!("package-{index}")),
        true,
        context.verbose,
    )
    .map_err(|error| error.with_context(&format!("substitute-only realization failed for {label}")))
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
