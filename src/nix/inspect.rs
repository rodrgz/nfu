use std::fmt::Write as _;
use std::path::Path;

use serde::Deserialize;

use crate::policy::TargetConfig;
use crate::resolution::{Evaluated, Inspection, NixFailure, PackageQuery};

use super::{eval_json, nix_string};

pub(crate) const INSPECT_NIX: &str = include_str!("inspect.nix");

/// The attribute that inspect.nix found not to evaluate.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum FailedAttr {
    Base,
    Check,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Answer {
    Failed {
        failed: FailedAttr,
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
        .map_err(|error| NixFailure::unreadable(&command, value.to_string(), error))?;
    if answers.len() != packages.len() {
        return Err(NixFailure::unreadable(
            &command,
            value.to_string(),
            "not one answer for each package",
        ));
    }
    Ok(answers
        .into_iter()
        .zip(packages)
        .map(|(answer, package)| match answer {
            Answer::Failed { failed } => Inspection::Failed {
                attr: match failed {
                    FailedAttr::Base => package.attr.clone(),
                    FailedAttr::Check => package.check_attr.clone(),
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

/// `nix eval` of the package's own installable can report a type error as a
/// missing attribute, so this goes through the package set.
pub(super) fn eval_package(
    cwd: &Path,
    target: &TargetConfig,
    attr: &str,
) -> Result<(), NixFailure> {
    let path = quoted_path(attr, ".");
    eval_json(
        cwd,
        &pkgs_root(target)?,
        Some(&format!("pkgs: builtins.seq pkgs.{path}.drvPath true")),
    )
    .map(drop)
}

/// Through `--apply`, because Nix reports a type error in an installable as a
/// missing attribute.
pub(super) fn check_target(cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure> {
    eval_json(
        cwd,
        &target.build_installable(),
        Some("x: builtins.seq x.drvPath true"),
    )
    .map(drop)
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
            "flake-attr target requires pkgsAttr in its nfu.targets entry",
        )
    })
}

/// `attr` as quoted Nix strings, one for each attribute of its path, as
/// package names go into the expression.
fn quoted_path(attr: &str, separator: &str) -> String {
    attr.split('.')
        .map(nix_string)
        .collect::<Vec<_>>()
        .join(separator)
}

fn expression(packages: &[PackageQuery]) -> String {
    let mut queries = String::new();
    for package in packages {
        let _ = writeln!(
            queries,
            "  {{ base = [ {} ]; check = [ {} ]; }}",
            quoted_path(&package.attr, " "),
            quoted_path(&package.check_attr, " ")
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
