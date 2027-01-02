mod probe;
#[cfg(test)]
pub(crate) mod tests;
mod waterfall;

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;

use crate::lockfile::{FlakeLock, LockedSource};
use crate::policy::{CacheUrl, DiscoveredPackages, ManagedPackage, PackagesConfig, TargetConfig};
use crate::shared::failure::FailureKind;

pub(crate) use probe::{
    LockedPackages, discover_packages, resolve_effective_policy, validate_locked_packages,
    verify_combined_binaries, verify_primary_input_locked,
};
pub(crate) use waterfall::{
    CandidateEvalResult, EvaluationContext, TargetedReprobeResult, evaluate_candidate_in_worktree,
    reprobe_cached_overrides_in_worktree,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NixFailureKind {
    NetworkInconclusive,
    ImportFromDerivationDisabled,
    Interrupted,
    OutputDrainTimeout,
    /// The command could not run to completion, so Nix judged nothing.
    Infrastructure,
    /// The binary that the locked source must provide would have to be built.
    MissingBinary,
    /// The primary dry run of a package that evaluates failed, so it says
    /// nothing about the package.
    PrimaryDryRun,
    /// Nix answered, but not in a form that nfu can read.
    UnreadableAnswer,
    EvalOrBuildFailure,
}

impl NixFailureKind {
    pub(crate) const fn failure_kind(self) -> FailureKind {
        match self {
            Self::NetworkInconclusive => FailureKind::Network,
            Self::Interrupted => FailureKind::Interrupted,
            Self::OutputDrainTimeout | Self::Infrastructure | Self::PrimaryDryRun => {
                FailureKind::Machine
            }
            Self::MissingBinary => FailureKind::NoAcceptableSource,
            Self::ImportFromDerivationDisabled
            | Self::UnreadableAnswer
            | Self::EvalOrBuildFailure => FailureKind::Failure,
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{summary}")]
pub(crate) struct NixFailure {
    pub(crate) kind: NixFailureKind,
    pub(crate) command: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) summary: String,
}

impl NixFailure {
    pub(crate) fn validation(command: impl Into<String>, summary: impl Into<String>) -> Self {
        let summary = summary.into();
        Self {
            kind: NixFailureKind::EvalOrBuildFailure,
            command: command.into(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            summary,
        }
    }

    /// An answer of Nix, `stdout`, that `error` says is not what was asked.
    pub(crate) fn unreadable(
        command: impl Into<String>,
        stdout: impl Into<String>,
        error: impl std::fmt::Display,
    ) -> Self {
        let summary = error.to_string();
        Self {
            kind: NixFailureKind::UnreadableAnswer,
            command: command.into(),
            exit_code: Some(0),
            stdout: stdout.into(),
            stderr: summary.clone(),
            summary,
        }
    }

    pub(super) fn with_context(mut self, context: &str) -> Self {
        self.summary = format!("{context}: {}", self.summary);
        self
    }

    pub(crate) fn format_diagnostic(&self) -> String {
        let mut s = format!(
            "Command: {}\nExit code: {:?}\nClassification: {:?}\nSummary: {}\n",
            self.command, self.exit_code, self.kind, self.summary
        );
        if !self.stderr.trim().is_empty() {
            s.push_str("\n--- stderr ---\n");
            s.push_str(&self.stderr);
            s.push('\n');
        }
        if !self.stdout.trim().is_empty() {
            s.push_str("\n--- stdout ---\n");
            s.push_str(&self.stdout);
            s.push('\n');
        }
        s
    }

    pub(crate) const fn aborts_resolution(&self) -> bool {
        !matches!(self.kind, NixFailureKind::EvalOrBuildFailure)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DryRunPlan {
    pub(crate) will_be_built: Vec<String>,
    pub(crate) will_be_fetched: Vec<String>,
    pub(crate) output_paths: Option<Vec<String>>,
    pub(crate) raw_stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuildOutput {
    pub(crate) store_path: String,
    pub(crate) link_suffix: OsString,
}

/// A package and the attribute that checks it, to be inspected together.
#[derive(Debug, Clone)]
pub(crate) struct PackageQuery {
    pub(crate) attr: String,
    pub(crate) check_attr: String,
}

/// What `tryEval` could tell about one package.
#[derive(Debug, Clone)]
pub(crate) enum Inspection {
    /// `attr`, the package or its check, does not evaluate.
    Failed {
        attr: String,
    },
    Evaluated(Evaluated),
}

/// The version and the markers that `mkOverlay` leaves, empty when missing.
#[derive(Debug, Clone, Default)]
pub(crate) struct Evaluated {
    pub(crate) version: String,
    pub(crate) nfu_input: String,
    pub(crate) nfu_revision: String,
    pub(crate) nfu_nar_hash: String,
}

pub(crate) trait FlakeInspectorPort {
    /// The `nfu` output of the flake, or None when the flake has none. A failure
    /// to evaluate is an error, never None. No failure shows the credentials of
    /// a URL.
    fn flake_nfu_output(&self, cwd: &Path) -> Result<Option<Value>, NixFailure>;
    fn flake_show_json(&self, cwd: &Path) -> Result<Value, NixFailure>;
    fn flake_attr_names(&self, cwd: &Path, attr: &str) -> Result<Vec<String>, NixFailure>;
    fn flake_update(&self, cwd: &Path, inputs: &[String]) -> Result<(), NixFailure>;
    /// Whether `flake.nix` sets `inputs.self.submodules`.
    fn flake_uses_submodules(&self, cwd: &Path) -> Result<bool, NixFailure>;
    fn settings_fingerprint(&self, cwd: &Path) -> Result<String, NixFailure>;
    fn check_locked_inputs(&self, cwd: &Path) -> Result<(), NixFailure>;
}

pub(crate) trait PackageDiscoveryPort {
    fn discovery_fingerprint(&self) -> String;
    fn preflight_target_eval(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure>;
    /// Whether the target's package set evaluates on its own. It tells an error
    /// of one package, which `tryEval` can't catch, from a broken flake.
    fn check_package_set(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure>;
    /// Evaluates what `build` would build, for Nix's own words on why discovery
    /// could not name a package.
    fn check_target(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure>;
    fn try_eval_module_spec(
        &self,
        cwd: &Path,
        target: &TargetConfig,
    ) -> Result<Option<Value>, NixFailure>;
    fn discover_packages_auto_standalone(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        primary_input: &str,
        packages: &PackagesConfig,
    ) -> Result<DiscoveredPackages, NixFailure>;
    fn resolve_explicit_packages(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        packages: &PackagesConfig,
        discovered_checks: &BTreeMap<String, String>,
        // Listed as not evaluating, without evaluating them.
        unevaluable: &[String],
    ) -> Result<Vec<ManagedPackage>, NixFailure>;
}

pub(crate) trait BuildProbePort {
    fn eval_raw(&self, cwd: &Path, installable: &str) -> Result<String, NixFailure>;
    /// Evaluates one package of the target, for Nix's own words on why it
    /// fails.
    fn eval_package(&self, cwd: &Path, target: &TargetConfig, attr: &str)
    -> Result<(), NixFailure>;
    /// One evaluation of all `packages`, answered in their order.
    fn inspect_packages(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        packages: &[PackageQuery],
    ) -> Result<Vec<Inspection>, NixFailure>;
    fn dry_run_installables(
        &self,
        cwd: &Path,
        installables: &[String],
    ) -> Result<DryRunPlan, NixFailure>;
    fn missing_remote_path(
        &self,
        cwd: &Path,
        installable: &str,
        cache: &CacheUrl,
    ) -> Result<Option<String>, NixFailure>;
    fn build_target(
        &self,
        cwd: &Path,
        installable: &str,
        temporary_out_link: &Path,
        build_command: Option<&[String]>,
        verbose: bool,
    ) -> Result<Vec<BuildOutput>, NixFailure>;
    fn realize_packages(
        &self,
        cwd: &Path,
        installables: &[String],
        temporary_out_link: &Path,
        binary_only: bool,
        verbose: bool,
    ) -> Result<(), NixFailure>;
    fn publish_output_links(
        &self,
        cwd: &Path,
        absolute_out_link: &Path,
        outputs: &[BuildOutput],
    ) -> Result<Vec<String>, NixFailure>;
    fn flake_check(&self, cwd: &Path, stream_output: bool) -> Result<(), NixFailure>;
    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String>;
    fn affected_package_drvs(
        &self,
        package_drvs: &[String],
        non_trivial_drvs: &[String],
    ) -> HashSet<String>;
}

pub(crate) trait NixResolutionPort: PackageDiscoveryPort + BuildProbePort {}
impl<T: PackageDiscoveryPort + BuildProbePort + ?Sized> NixResolutionPort for T {}

pub(crate) trait NixToolchainPort: FlakeInspectorPort + NixResolutionPort {}
impl<T: FlakeInspectorPort + NixResolutionPort + ?Sized> NixToolchainPort for T {}

pub(crate) trait ReleaseArchivePort {
    fn limit(&self) -> usize;
    fn describe(&self, lock: &FlakeLock, input: &str) -> String;
    fn source(
        &self,
        lock: &FlakeLock,
        input: &str,
        index: usize,
        worktree: &Path,
    ) -> Result<Option<LockedSource>, EvalDiag>;
    fn metrics(&self) -> String;
}

#[derive(Debug)]
pub(crate) struct EvalDiag {
    pub(crate) headline: String,
    pub(crate) log: String,
    pub(crate) kind: FailureKind,
}

impl EvalDiag {
    pub(crate) fn from_error(err: impl std::fmt::Display, kind: FailureKind) -> Self {
        let msg = err.to_string();
        Self {
            headline: msg.clone(),
            log: msg,
            kind,
        }
    }

    /// `failure_kind` is what an evaluation or build failure means to the
    /// caller. The other kinds speak for themselves.
    pub(crate) fn from_nix(
        err: &NixFailure,
        network_summary: &str,
        failure_summary: &str,
        failure_kind: FailureKind,
    ) -> Self {
        let headline = match err.kind {
            NixFailureKind::NetworkInconclusive => format!("{network_summary}: {}", err.summary),
            NixFailureKind::Interrupted
            | NixFailureKind::ImportFromDerivationDisabled
            | NixFailureKind::OutputDrainTimeout
            | NixFailureKind::MissingBinary
            | NixFailureKind::PrimaryDryRun => err.summary.clone(),
            NixFailureKind::Infrastructure => format!(
                "a command did not run to completion, so nothing was decided: {}",
                err.summary
            ),
            NixFailureKind::UnreadableAnswer => {
                format!("could not read the answer of Nix: {}", err.summary)
            }
            NixFailureKind::EvalOrBuildFailure => format!("{failure_summary}: {}", err.summary),
        };
        let kind = match err.kind {
            NixFailureKind::EvalOrBuildFailure => failure_kind,
            other => other.failure_kind(),
        };
        Self {
            headline,
            log: err.format_diagnostic(),
            kind,
        }
    }
}
