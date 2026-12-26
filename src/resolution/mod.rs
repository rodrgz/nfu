mod probe;
#[cfg(test)]
pub(crate) mod tests;
mod waterfall;

use std::path::Path;

use serde_json::Value;

use crate::lockfile::{FlakeLock, LockedSource};
use crate::policy::{ManagedPackage, PackagesConfig, TargetConfig};

pub(crate) use probe::{discover_packages, resolve_effective_policy, run_full_validation};
pub(crate) use waterfall::{
    CandidateEvalResult, EvaluationContext, evaluate_candidate_in_worktree,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NixFailureKind {
    NetworkInconclusive,
    Interrupted,
    EvalOrBuildFailure,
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
    pub(crate) raw_stderr: String,
}

pub(crate) trait FlakeInspectorPort {
    fn flake_show_json(&self, cwd: &Path) -> Result<Value, NixFailure>;
    fn flake_attr_names(&self, cwd: &Path, attr: &str) -> Result<Vec<String>, NixFailure>;
    fn flake_update(&self, cwd: &Path, inputs: &[String]) -> Result<(), NixFailure>;
}

pub(crate) trait PackageDiscoveryPort {
    fn preflight_target_eval(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure>;
    fn try_eval_module_spec(
        &self,
        cwd: &Path,
        target: &TargetConfig,
    ) -> Result<Option<Value>, NixFailure>;
    fn discover_packages_via_module(
        &self,
        cwd: &Path,
        target: &TargetConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure>;
    fn discover_packages_auto_standalone(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        primary_input: &str,
        packages: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure>;
    fn resolve_explicit_packages(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        packages: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure>;
}

pub(crate) trait BuildProbePort {
    fn eval_raw(&self, cwd: &Path, installable: &str) -> Result<String, NixFailure>;
    fn dry_run_installables(
        &self,
        cwd: &Path,
        installables: &[String],
    ) -> Result<DryRunPlan, NixFailure>;
    fn configured_substituters(&self, cwd: &Path) -> Vec<String>;
    fn missing_remote_path(
        &self,
        cwd: &Path,
        installable: &str,
        store_urls: &[String],
    ) -> Result<Option<String>, NixFailure>;
    fn build_no_link(
        &self,
        cwd: &Path,
        installable: &str,
        build_command: Option<&[String]>,
        stream_output: bool,
    ) -> Result<(), NixFailure>;
    fn flake_check(&self, cwd: &Path, stream_output: bool) -> Result<(), NixFailure>;
    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String>;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvalFailureKind {
    Network,
    Interrupted,
    LocalModule,
    Other,
}

#[derive(Debug)]
pub(crate) struct EvalDiag {
    pub(crate) headline: String,
    pub(crate) log: String,
    pub(crate) kind: EvalFailureKind,
}

impl EvalDiag {
    pub(crate) fn from_error(err: impl std::fmt::Display, kind: EvalFailureKind) -> Self {
        let msg = err.to_string();
        Self {
            headline: msg.clone(),
            log: msg,
            kind,
        }
    }

    pub(crate) fn from_nix(
        err: &NixFailure,
        network_summary: &str,
        failure_summary: &str,
        failure_kind: EvalFailureKind,
    ) -> Self {
        let (headline, kind) = match err.kind {
            NixFailureKind::NetworkInconclusive => (
                format!("{network_summary}: {}", err.summary),
                EvalFailureKind::Network,
            ),
            NixFailureKind::Interrupted => (err.summary.clone(), EvalFailureKind::Interrupted),
            NixFailureKind::EvalOrBuildFailure => {
                (format!("{failure_summary}: {}", err.summary), failure_kind)
            }
        };
        Self {
            headline,
            log: err.format_diagnostic(),
            kind,
        }
    }
}
