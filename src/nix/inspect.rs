use std::fmt::Write as _;
use std::path::Path;

use serde::Deserialize;

use crate::policy::TargetConfig;
use crate::resolution::{Evaluated, Inspection, NixFailure, PackageQuery};

use super::{eval_json, nix_string, parse_failure};

pub(crate) const INSPECT_NIX: &str = include_str!("inspect.nix");

#[derive(Deserialize)]
#[serde(untagged)]
enum Answer {
    Failed {
        failed: String,
    },
    #[serde(rename_all = "camelCase")]
    Evaluated {
        version: String,
        nfu_input: String,
        nfu_revision: String,
        nfu_nar_hash: String,
    },
}

pub(super) fn inspect_packages(
    cwd: &Path,
    target: &TargetConfig,
    packages: &[PackageQuery],
) -> Result<Vec<Inspection>, NixFailure> {
    let root = pkgs_root(target)?;
    let value = eval_json(cwd, &root, Some(&expression(packages)))?;
    let command = format!("nix eval {root} --apply <inspect>");
    let answers: Vec<Answer> = serde_json::from_value(value.clone())
        .map_err(|error| parse_failure(&command, value.to_string(), error.to_string()))?;
    if answers.len() != packages.len() {
        return Err(parse_failure(
            &command,
            value.to_string(),
            "not one answer for each package".to_string(),
        ));
    }
    Ok(answers
        .into_iter()
        .zip(packages)
        .map(|(answer, package)| match answer {
            Answer::Failed { failed } => Inspection::Failed {
                attr: if failed == "check" {
                    package.check_attr.clone()
                } else {
                    package.attr.clone()
                },
            },
            Answer::Evaluated {
                version,
                nfu_input,
                nfu_revision,
                nfu_nar_hash,
            } => Inspection::Evaluated(Evaluated {
                version,
                nfu_input,
                nfu_revision,
                nfu_nar_hash,
            }),
        })
        .collect())
}

/// Forces the package set without any package of its own choosing.
pub(super) fn check_package_set(cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure> {
    eval_json(
        cwd,
        &pkgs_root(target)?,
        Some("pkgs: builtins.seq (pkgs.stdenv.hostPlatform.system or null) true"),
    )
    .map(drop)
}

fn pkgs_root(target: &TargetConfig) -> Result<String, NixFailure> {
    target.pkgs_attr_root().ok_or_else(|| {
        NixFailure::validation(
            "inspect packages",
            "flake-attr target requires pkgs_attr in nfu.toml",
        )
    })
}

/// Package names go into the expression as quoted strings, one per attribute
/// of their path.
fn expression(packages: &[PackageQuery]) -> String {
    let path = |attr: &str| {
        attr.split('.')
            .map(nix_string)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut queries = String::new();
    for package in packages {
        let _ = writeln!(
            queries,
            "  {{ base = [ {} ]; check = [ {} ]; }}",
            path(&package.attr),
            path(&package.check_attr)
        );
    }
    format!("(\n{INSPECT_NIX}) [\n{queries}]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_are_quoted_one_attribute_at_a_time() {
        let expression = expression(&[PackageQuery {
            attr: r#"set.we"ird${x}\"#.to_string(),
            check_attr: "set.check".to_string(),
        }]);
        assert!(
            expression.ends_with(
                "[\n  { base = [ \"set\" \"we\\\"ird\\${x}\\\\\" ]; check = [ \"set\" \"check\" ]; }\n]"
            ),
            "{expression}"
        );
    }
}
