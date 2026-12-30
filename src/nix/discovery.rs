use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde_json::Value;

use crate::policy::{DiscoveredPackages, ManagedPackage, PackagesConfig, TargetConfig};
use crate::resolution::{NixFailure, NixFailureKind};

use super::{eval_json, nix_string};

pub(crate) const DISCOVERY_NIX: &str = include_str!("../../lib/discovery.nix");
/// The argument of `DISCOVERY_NIX`.
pub(crate) const CHANNEL_PKGS_NIX: &str = include_str!("../../lib/channel-pkgs.nix");

fn discovery_expression() -> String {
    format!("(\n{DISCOVERY_NIX}\n) (\n{CHANNEL_PKGS_NIX}\n)")
}

pub(crate) fn discover_packages_auto_standalone(
    cwd: &Path,
    target: &TargetConfig,
    primary_input: &str,
    packages_cfg: &PackagesConfig,
) -> Result<DiscoveredPackages, NixFailure> {
    let installable = format!(".#{}", target.attr);
    let include = nix_strings(&packages_cfg.include);
    let exclude = nix_strings(&packages_cfg.exclude);
    let policy = policy_map(packages_cfg);
    let apply = format!(
        r#"target:
let
  discovery = {discovery};
  primaryInputName = {primary};
  specialArgs = target._module.specialArgs or {{}};
  flakeInputs = specialArgs.inputs or {{}};
  primaryInput = if builtins.hasAttr primaryInputName flakeInputs then flakeInputs.${{primaryInputName}} else null;
in discovery.discoverFromTargetReport {{
  inherit target primaryInput;
  mode = "auto";
  include = [ {include} ];
  exclude = [ {exclude} ];
  policy = {{ {policy} }};
}}"#,
        discovery = discovery_expression(),
        primary = nix_string(primary_input),
    );
    let value = eval_json(cwd, &installable, Some(&apply))?;
    parse_discovered_packages(
        &value,
        &format!("nix eval {installable} --apply <auto-discovery>"),
    )
}

pub(crate) fn resolve_explicit_packages(
    cwd: &Path,
    target: &TargetConfig,
    packages_cfg: &PackagesConfig,
    discovered_checks: &BTreeMap<String, String>,
    unevaluable: &[String],
) -> Result<Vec<ManagedPackage>, NixFailure> {
    if packages_cfg.include.is_empty() {
        return Ok(Vec::new());
    }
    let pkgs_root = target.pkgs_attr_root().ok_or_else(|| {
        let summary = "flake-attr target requires pkgs_attr in nfu.toml".to_string();
        NixFailure {
            kind: NixFailureKind::EvalOrBuildFailure,
            command: "resolve_explicit_packages".to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: summary.clone(),
            summary,
        }
    })?;

    let mut checks = String::new();
    for (attr, check) in discovered_checks {
        let _ = write!(checks, "{} = {}; ", nix_string(attr), nix_string(check));
    }
    let apply = format!(
        r"pkgs:
let
  discovery = {discovery};
in discovery.discoverExplicit {{
  inherit pkgs;
  include = [ {include} ];
  policy = {{ {policy} }};
  discoveredChecks = {{ {checks} }};
  unevaluable = [ {unevaluable} ];
}}",
        discovery = discovery_expression(),
        include = nix_strings(&packages_cfg.include),
        policy = policy_map(packages_cfg),
        unevaluable = nix_strings(unevaluable),
    );
    let value = eval_json(cwd, &pkgs_root, Some(&apply))?;
    parse_managed_packages(&value, &format!("nix eval {pkgs_root} --apply <explicit>"))
}

fn nix_strings(values: &[String]) -> String {
    let cap = values.iter().map(|v| v.len() + 3).sum();
    let mut out = String::with_capacity(cap);
    for (idx, value) in values.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&nix_string(value));
    }
    out
}

fn policy_map(packages_cfg: &PackagesConfig) -> String {
    let mut out = String::new();
    for (idx, (attr, policy)) in packages_cfg.policy.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let allow = match policy.allow_local_build {
            Some(true) => "true",
            Some(false) => "false",
            None => "null",
        };
        let check = policy
            .check_attr
            .as_deref()
            .map_or_else(|| "null".to_string(), nix_string);
        let _ = write!(
            out,
            "{} = {{ allowLocalBuild = {allow}; checkAttr = {check}; }};",
            nix_string(attr),
        );
    }
    out
}

fn parse_discovered_packages(
    value: &Value,
    command: &str,
) -> Result<DiscoveredPackages, NixFailure> {
    crate::policy::parse_discovered_packages(value).map_err(|error| {
        let summary = error.to_string();
        NixFailure {
            kind: NixFailureKind::EvalOrBuildFailure,
            command: command.to_string(),
            exit_code: Some(0),
            stdout: value.to_string(),
            stderr: summary.clone(),
            summary,
        }
    })
}

fn parse_managed_packages(value: &Value, command: &str) -> Result<Vec<ManagedPackage>, NixFailure> {
    crate::policy::parse_managed_packages(value).map_err(|error| {
        let summary = error.to_string();
        NixFailure {
            kind: NixFailureKind::EvalOrBuildFailure,
            command: command.to_string(),
            exit_code: Some(0),
            stdout: value.to_string(),
            stderr: summary.clone(),
            summary,
        }
    })
}
