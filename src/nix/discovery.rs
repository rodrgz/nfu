use std::path::Path;

use serde_json::Value;

use crate::policy::{ManagedPackage, PackagesConfig, TargetConfig};
use crate::resolution::{NixFailure, NixFailureKind};

use super::{NixCliAdapter, nix_string};

pub(crate) const DISCOVERY_NIX: &str = include_str!("../../lib/discovery.nix");

impl NixCliAdapter {
    pub(crate) fn discover_packages_via_module_impl(
        &self,
        cwd: &Path,
        target: &TargetConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        let installable = format!(".#{}", target.attr);
        let apply = "cfg: cfg.config.programs.nfu._internal.discover cfg";
        let value = self.eval_json_impl(cwd, &installable, Some(apply))?;
        parse_managed_packages(
            &value,
            &format!("nix eval {} --apply '{}'", installable, apply),
        )
    }

    pub(crate) fn discover_packages_auto_standalone_impl(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        primary_input: &str,
        packages_cfg: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        let installable = format!(".#{}", target.attr);
        let include = nix_strings(&packages_cfg.include);
        let exclude = nix_strings(&packages_cfg.exclude);
        let policy = policy_map(packages_cfg);
        let apply = format!(
            r#"target:
let
  discovery = import (builtins.toFile "nfu-discovery.nix" {discovery});
  primaryInputName = {primary};
  specialArgs = target._module.specialArgs or {{}};
  flakeInputs = specialArgs.inputs or {{}};
  primaryInput = if builtins.hasAttr primaryInputName flakeInputs then flakeInputs.${{primaryInputName}} else null;
in discovery.discoverFromTarget {{
  inherit target primaryInput;
  mode = "auto";
  include = [ {include} ];
  exclude = [ {exclude} ];
  policy = {{ {policy} }};
}}"#,
            discovery = nix_string(DISCOVERY_NIX),
            primary = nix_string(primary_input),
            include = include,
            exclude = exclude,
            policy = policy,
        );
        let value = self.eval_json_impl(cwd, &installable, Some(&apply))?;
        parse_managed_packages(
            &value,
            &format!("nix eval {} --apply <auto-discovery>", installable),
        )
    }

    pub(crate) fn resolve_explicit_packages_impl(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        packages_cfg: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        if packages_cfg.include.is_empty() {
            return Ok(Vec::new());
        }
        let pkgs_root = target
            .target_type
            .pkgs_attr_root(&target.attr, target.pkgs_attr.as_deref())
            .ok_or_else(|| {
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

        let apply = format!(
            r#"pkgs:
let
  discovery = import (builtins.toFile "nfu-discovery.nix" {discovery});
in discovery.discoverExplicit {{
  inherit pkgs;
  include = [ {include} ];
  policy = {{ {policy} }};
}}"#,
            discovery = nix_string(DISCOVERY_NIX),
            include = nix_strings(&packages_cfg.include),
            policy = policy_map(packages_cfg),
        );
        let value = self.eval_json_impl(cwd, &pkgs_root, Some(&apply))?;
        parse_managed_packages(
            &value,
            &format!("nix eval {} --apply <explicit>", pkgs_root),
        )
    }
}

fn nix_strings(values: &[String]) -> String {
    values
        .iter()
        .map(|value| nix_string(value))
        .collect::<Vec<_>>()
        .join(" ")
}

fn policy_map(packages_cfg: &PackagesConfig) -> String {
    packages_cfg
        .policy
        .iter()
        .map(|(attr, policy)| {
            let allow = match policy.allow_local_build {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            };
            let check = policy
                .check_attr
                .as_deref()
                .map(nix_string)
                .unwrap_or_else(|| "null".to_string());
            format!(
                "{} = {{ allowLocalBuild = {}; checkAttr = {}; }};",
                nix_string(attr),
                allow,
                check,
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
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
