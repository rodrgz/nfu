use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

use crate::policy::{ManagedPackage, PackagesConfig, TargetConfig};
use crate::resolution::{DryRunPlan, NixFailure, NixFailureKind, NixToolchainPort};

mod discovery;
mod dry_run;
mod process;
mod remote_cache;

use dry_run::{is_trivial_local_drv, parse_dry_run_output};
use process::{CommandOutput, run_command_streaming_or_captured};
use remote_cache::RemoteCacheMemo;

#[derive(Debug)]
pub struct NixCliAdapter {
    pub(crate) remote_cache_memo: RefCell<RemoteCacheMemo>,
    pub(crate) supports_json_format: Cell<bool>,
}

impl Default for NixCliAdapter {
    fn default() -> Self {
        Self {
            remote_cache_memo: RefCell::default(),
            supports_json_format: Cell::new(true),
        }
    }
}

impl NixCliAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn run_raw_command(
        &self,
        cwd: &Path,
        args: &[String],
        stream_output: bool,
    ) -> Result<CommandOutput, NixFailure> {
        run_command_streaming_or_captured(cwd, "nix", args, stream_output)
    }

    pub(crate) fn eval_json_impl(
        &self,
        cwd: &Path,
        installable: &str,
        apply: Option<&str>,
    ) -> Result<Value, NixFailure> {
        let mut args = vec![
            "eval".to_string(),
            "--json".to_string(),
            "--no-update-lock-file".to_string(),
            installable.to_string(),
        ];
        if let Some(expression) = apply {
            args.push("--apply".to_string());
            args.push(expression.to_string());
        }
        let command = format!("nix {}", args.join(" "));
        let output = self.run_raw_command(cwd, &args, false)?;
        let (stdout, _) = check_command_output(&command, &output)?;
        serde_json::from_str(&stdout)
            .map_err(|error| parse_failure(&command, stdout, error.to_string()))
    }

    pub(crate) fn eval_raw_impl(
        &self,
        cwd: &Path,
        installable: &str,
    ) -> Result<String, NixFailure> {
        let args = vec![
            "eval".to_string(),
            "--raw".to_string(),
            "--no-update-lock-file".to_string(),
            installable.to_string(),
        ];
        let command = format!("nix {}", args.join(" "));
        let output = self.run_raw_command(cwd, &args, false)?;
        let (stdout, _) = check_command_output(&command, &output)?;
        Ok(stdout.trim().to_string())
    }
}

impl NixToolchainPort for NixCliAdapter {
    fn flake_show_json(&self, cwd: &Path) -> Result<Value, NixFailure> {
        let args = vec![
            "flake".to_string(),
            "show".to_string(),
            "--json".to_string(),
            "--no-update-lock-file".to_string(),
            ".".to_string(),
        ];
        let command = format!("nix {}", args.join(" "));
        let output = self.run_raw_command(cwd, &args, false)?;
        let (stdout, _) = check_command_output(&command, &output)?;
        serde_json::from_str(&stdout)
            .map_err(|error| parse_failure(&command, stdout, error.to_string()))
    }

    fn flake_update(&self, cwd: &Path, inputs: &[String]) -> Result<(), NixFailure> {
        let mut args = vec!["flake".to_string(), "update".to_string()];
        args.extend(inputs.iter().cloned());
        let command = format!("nix {}", args.join(" "));
        let output = self.run_raw_command(cwd, &args, false)?;
        check_command_output(&command, &output).map(|_| ())
    }

    fn preflight_target_eval(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure> {
        if let Some(pkgs_root) = target
            .target_type
            .pkgs_attr_root(&target.attr, target.pkgs_attr.as_deref())
        {
            self.eval_raw_impl(cwd, &format!("{}.hello.drvPath", pkgs_root))?;
            Ok(())
        } else {
            let args = vec![
                "flake".to_string(),
                "metadata".to_string(),
                "--json".to_string(),
                "--no-update-lock-file".to_string(),
                ".".to_string(),
            ];
            let command = format!("nix {}", args.join(" "));
            let output = self.run_raw_command(cwd, &args, false)?;
            check_command_output(&command, &output).map(|_| ())
        }
    }

    fn try_eval_module_spec(
        &self,
        cwd: &Path,
        target: &TargetConfig,
    ) -> Result<Option<Value>, NixFailure> {
        let Some(spec_attr) = target.target_type.spec_installable(&target.attr) else {
            return Ok(None);
        };
        let args = vec![
            "eval".to_string(),
            "--json".to_string(),
            "--no-update-lock-file".to_string(),
            spec_attr,
        ];
        let command = format!("nix {}", args.join(" "));
        let output = self.run_raw_command(cwd, &args, false)?;
        if let Err(error) = check_command_output(&command, &output) {
            if error.kind == NixFailureKind::NetworkInconclusive
                || error.kind == NixFailureKind::Interrupted
            {
                return Err(error);
            }
            let lower = output.stderr.to_ascii_lowercase();
            if lower.contains("does not provide attribute")
                || lower.contains("attribute 'nfu' missing")
                || lower.contains("attribute '_internal' missing")
                || lower.contains("attribute 'programs' missing")
            {
                return Ok(None);
            }
            return Err(error);
        }
        serde_json::from_str(&output.stdout)
            .map(Some)
            .map_err(|error| parse_failure(&command, output.stdout, error.to_string()))
    }

    fn discover_packages_via_module(
        &self,
        cwd: &Path,
        target: &TargetConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        self.discover_packages_via_module_impl(cwd, target)
    }

    fn discover_packages_auto_standalone(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        primary_input: &str,
        packages_cfg: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        self.discover_packages_auto_standalone_impl(cwd, target, primary_input, packages_cfg)
    }

    fn resolve_explicit_packages(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        packages_cfg: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        self.resolve_explicit_packages_impl(cwd, target, packages_cfg)
    }

    fn eval_raw(&self, cwd: &Path, installable: &str) -> Result<String, NixFailure> {
        self.eval_raw_impl(cwd, installable)
    }

    fn dry_run_installables(
        &self,
        cwd: &Path,
        installables: &[String],
    ) -> Result<DryRunPlan, NixFailure> {
        if installables.is_empty() {
            return Ok(DryRunPlan::default());
        }
        let mut args = vec![
            "build".to_string(),
            "--dry-run".to_string(),
            "--no-update-lock-file".to_string(),
            "--log-format".to_string(),
            "raw".to_string(),
        ];
        args.extend(installables.iter().cloned());
        let command = format!("nix {}", args.join(" "));
        let output = self.run_raw_command(cwd, &args, false)?;
        let (_, stderr) = check_command_output(&command, &output)?;
        Ok(parse_dry_run_output(&stderr))
    }

    fn configured_substituters(&self, cwd: &Path) -> Vec<String> {
        let mut urls = Vec::new();
        let mut seen = BTreeSet::new();
        for key in ["substituters", "extra-substituters"] {
            let args = vec!["config".to_string(), "show".to_string(), key.to_string()];
            let Ok(output) = self.run_raw_command(cwd, &args, false) else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            for token in output.stdout.split_whitespace() {
                if !token.is_empty() && seen.insert(token.to_string()) {
                    urls.push(token.to_string());
                }
            }
        }
        if urls.is_empty() {
            urls.push(remote_cache::DEFAULT_REMOTE_CACHE.to_string());
        }
        urls
    }

    fn remote_caches_have_closure(
        &self,
        cwd: &Path,
        installable: &str,
        store_urls: &[String],
    ) -> Result<bool, NixFailure> {
        self.remote_caches_have_closure_impl(cwd, installable, store_urls)
    }

    fn build_no_link(
        &self,
        cwd: &Path,
        installable: &str,
        build_command: Option<&[String]>,
        stream_output: bool,
    ) -> Result<(), NixFailure> {
        let (bin, args) = resolve_build_invocation(build_command, installable, stream_output);
        let output = run_command_streaming_or_captured(cwd, &bin, &args, stream_output)?;
        let command = format!("{} {}", bin, args.join(" "));
        check_command_output(&command, &output).map(|_| ())
    }

    fn flake_check(&self, cwd: &Path, stream_output: bool) -> Result<(), NixFailure> {
        let args = vec![
            "flake".to_string(),
            "check".to_string(),
            "--no-update-lock-file".to_string(),
        ];
        let output = run_command_streaming_or_captured(cwd, "nix", &args, stream_output)?;
        let command = format!("nix {}", args.join(" "));
        check_command_output(&command, &output).map(|_| ())
    }

    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String> {
        drvs.iter()
            .filter(|path| !is_trivial_local_drv(path))
            .cloned()
            .collect()
    }
}

pub(crate) fn is_network_error_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "unable to download",
        "couldn't resolve host",
        "could not resolve host",
        "failed to connect",
        "connection timed out",
        "operation timed out",
        "temporary failure in name resolution",
        "network is unreachable",
        "ssl connect error",
        "don't have internet access",
        "http error 500",
        "http error 502",
        "http error 503",
        "http error 504",
        "error querying substituter",
        "substituter returned",
    ];
    PATTERNS.iter().any(|pattern| lower.contains(pattern))
        || (lower.contains("substituter") && lower.contains("failed"))
}

pub(crate) fn check_command_output(
    command: &str,
    output: &CommandOutput,
) -> Result<(String, String), NixFailure> {
    let combined = format!("{}\n{}", output.stdout, output.stderr);
    if is_network_error_text(&combined) {
        return Err(NixFailure {
            kind: NixFailureKind::NetworkInconclusive,
            command: command.to_string(),
            exit_code: output.status.code(),
            stdout: output.stdout.clone(),
            stderr: output.stderr.clone(),
            summary: first_meaningful_line(&output.stderr)
                .unwrap_or_else(|| "network or binary cache error".to_string()),
        });
    }
    if !output.status.success() {
        return Err(NixFailure {
            kind: NixFailureKind::EvalOrBuildFailure,
            command: command.to_string(),
            exit_code: output.status.code(),
            stdout: output.stdout.clone(),
            stderr: output.stderr.clone(),
            summary: first_meaningful_line(&output.stderr)
                .unwrap_or_else(|| format!("command exited with {:?}", output.status.code())),
        });
    }
    Ok((output.stdout.clone(), output.stderr.clone()))
}

pub(crate) fn first_meaningful_line(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("error:") || trimmed.starts_with("warning: unable to download") {
            return Some(trimmed.to_string());
        }
    }
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

pub(crate) fn parse_failure(command: &str, stdout: String, summary: String) -> NixFailure {
    NixFailure {
        kind: NixFailureKind::EvalOrBuildFailure,
        command: command.to_string(),
        exit_code: Some(0),
        stdout,
        stderr: summary.clone(),
        summary,
    }
}

pub(crate) fn nix_string(value: &str) -> String {
    let mut output = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '$' => output.push_str("\\$"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

fn resolve_build_invocation(
    build_command: Option<&[String]>,
    installable: &str,
    stream_output: bool,
) -> (String, Vec<String>) {
    if stream_output
        && let Some(template) = build_command
        && let Some((bin, rest)) = template.split_first()
    {
        let mut replaced = false;
        let mut args = rest
            .iter()
            .map(|arg| {
                if arg.contains("{target}") {
                    replaced = true;
                    arg.replace("{target}", installable)
                } else {
                    arg.clone()
                }
            })
            .collect::<Vec<_>>();
        if !replaced {
            args.push(installable.to_string());
        }
        return (bin.clone(), args);
    }
    (
        "nix".to_string(),
        vec![
            "build".to_string(),
            "--no-link".to_string(),
            "--no-update-lock-file".to_string(),
            installable.to_string(),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_network_warning_even_when_command_succeeds() {
        let stderr = "warning: unable to download 'https://cache.nixos.org/abc.narinfo': Couldn't resolve host name (6)\n";
        assert!(is_network_error_text(stderr));
    }

    #[test]
    fn resolves_custom_build_command_template_only_for_streaming() {
        let target = ".#nixosConfigurations.lambda.config.system.build.toplevel";
        let template = vec![
            "nom".to_string(),
            "build".to_string(),
            "--no-link".to_string(),
            "{target}".to_string(),
        ];
        let (bin, args) = resolve_build_invocation(Some(&template), target, true);
        assert_eq!(bin, "nom");
        assert_eq!(args, vec!["build", "--no-link", target]);

        let (captured_bin, _) = resolve_build_invocation(Some(&template), target, false);
        assert_eq!(captured_bin, "nix");
    }

    #[test]
    fn escapes_embedded_nix_source() {
        let escaped = nix_string("a\"b\\c\n${value}");
        assert_eq!(escaped, "\"a\\\"b\\\\c\\n\\${value}\"");
    }
}
