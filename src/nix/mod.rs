use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use serde_json::Value;

use crate::policy::{ManagedPackage, PackagesConfig, TargetConfig, TargetType};
use crate::resolution::{
    BuildProbePort, DryRunPlan, FlakeInspectorPort, NixFailure, NixFailureKind,
    PackageDiscoveryPort,
};
use crate::shared::process::{CommandOutput, ProcessError, run_command};

mod discovery;
mod dry_run;
mod releases;
mod remote_cache;

use dry_run::{is_trivial_local_drv, parse_dry_run_output};
pub(crate) use releases::S3ReleaseArchiveAdapter;
use remote_cache::RemoteCacheMemo;

const NETWORK_ERROR_PATTERNS: &[&str] = &[
    "unable to download",
    "couldn't resolve host",
    "could not resolve host",
    "failed to connect",
    "connection reset by peer",
    "couldn't connect to server",
    "http error 429",
    "tls handshake",
    "ssl certificate problem",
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

#[derive(Debug)]
pub(crate) struct NixCliAdapter {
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
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn run_raw_command<S: AsRef<str>>(
        cwd: &Path,
        args: &[S],
        stream_output: bool,
    ) -> Result<CommandOutput, NixFailure> {
        run_process(cwd, "nix", args, stream_output)
    }

    pub(crate) fn eval_json(
        cwd: &Path,
        installable: &str,
        apply: Option<&str>,
    ) -> Result<Value, NixFailure> {
        let mut args = Vec::with_capacity(if apply.is_some() { 6 } else { 4 });
        args.extend(["eval", "--json", "--no-update-lock-file", installable]);
        if let Some(expression) = apply {
            args.push("--apply");
            args.push(expression);
        }
        let output = Self::run_raw_command(cwd, &args, false)?;
        let (stdout, _) = check_command_output(|| format_command("nix", &args), &output, None)?;
        serde_json::from_str(&stdout).map_err(|error| {
            parse_failure(&format_command("nix", &args), stdout, error.to_string())
        })
    }
}

impl FlakeInspectorPort for NixCliAdapter {
    fn flake_show_json(&self, cwd: &Path) -> Result<Value, NixFailure> {
        let args = ["flake", "show", "--json", "--no-update-lock-file", "."];
        let output = Self::run_raw_command(cwd, &args, false)?;
        let (stdout, _) = check_command_output(|| format_command("nix", &args), &output, None)?;
        serde_json::from_str(&stdout).map_err(|error| {
            parse_failure(&format_command("nix", &args), stdout, error.to_string())
        })
    }

    fn flake_attr_names(&self, cwd: &Path, attr: &str) -> Result<Vec<String>, NixFailure> {
        let installable = format!(".#{attr}");
        let value = Self::eval_json(cwd, &installable, Some("builtins.attrNames"))?;
        serde_json::from_value(value).map_err(|error| {
            parse_failure(
                &format!(
                    "nix eval --json --no-update-lock-file {installable} --apply builtins.attrNames"
                ),
                String::new(),
                error.to_string(),
            )
        })
    }

    fn flake_update(&self, cwd: &Path, inputs: &[String]) -> Result<(), NixFailure> {
        let mut args = Vec::with_capacity(3 + inputs.len());
        args.extend(["flake", "update"]);
        if !inputs.is_empty() {
            args.push("--");
            args.extend(inputs.iter().map(String::as_str));
        }
        let output = Self::run_raw_command(cwd, &args, false)?;
        let (stdout, stderr) =
            check_command_output(|| format_command("nix", &args), &output, None)?;
        if let Some(warning) = unmatched_flake_input_warning(&stderr) {
            return Err(NixFailure {
                kind: NixFailureKind::EvalOrBuildFailure,
                command: format_command("nix", &args),
                exit_code: output.status.code(),
                stdout,
                stderr,
                summary: warning,
            });
        }
        Ok(())
    }
}

impl PackageDiscoveryPort for NixCliAdapter {
    fn preflight_target_eval(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure> {
        if let Some(pkgs_root) = target.pkgs_attr_root() {
            let value = Self::eval_json(cwd, &pkgs_root, Some("builtins.isAttrs"))?;
            if value.as_bool() == Some(true) {
                Ok(())
            } else {
                let summary = format!("target package root '{pkgs_root}' is not an attribute set");
                Err(NixFailure {
                    kind: NixFailureKind::EvalOrBuildFailure,
                    command: format!(
                        "nix eval --json --no-update-lock-file {pkgs_root} --apply builtins.isAttrs"
                    ),
                    exit_code: Some(0),
                    stdout: value.to_string(),
                    stderr: summary.clone(),
                    summary,
                })
            }
        } else {
            let args = ["flake", "metadata", "--json", "--no-update-lock-file", "."];
            let output = Self::run_raw_command(cwd, &args, false)?;
            check_command_output(|| format_command("nix", &args), &output, None).map(|_| ())
        }
    }

    fn try_eval_module_spec(
        &self,
        cwd: &Path,
        target: &TargetConfig,
    ) -> Result<Option<Value>, NixFailure> {
        let Some(spec_attr) = spec_installable(target) else {
            return Ok(None);
        };
        let args = [
            "eval",
            "--json",
            "--no-update-lock-file",
            spec_attr.as_str(),
        ];
        let output = Self::run_raw_command(cwd, &args, false)?;
        let stdout = match check_command_output(|| format_command("nix", &args), &output, None) {
            Ok((stdout, _)) => stdout,
            Err(error) => {
                if error.kind == NixFailureKind::NetworkInconclusive
                    || error.kind == NixFailureKind::Interrupted
                {
                    return Err(error);
                }
                if contains_ascii_ci(&error.stderr, "does not provide attribute")
                    || contains_ascii_ci(&error.stderr, "attribute 'nfu' missing")
                    || contains_ascii_ci(&error.stderr, "attribute '_internal' missing")
                    || contains_ascii_ci(&error.stderr, "attribute 'programs' missing")
                {
                    return Ok(None);
                }
                return Err(error);
            }
        };
        serde_json::from_str(&stdout).map(Some).map_err(|error| {
            parse_failure(&format_command("nix", &args), stdout, error.to_string())
        })
    }

    fn discover_packages_auto_standalone(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        primary_input: &str,
        packages_cfg: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        discovery::discover_packages_auto_standalone(cwd, target, primary_input, packages_cfg)
    }

    fn resolve_explicit_packages(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        packages_cfg: &PackagesConfig,
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        discovery::resolve_explicit_packages(cwd, target, packages_cfg)
    }
}

impl BuildProbePort for NixCliAdapter {
    fn eval_raw(&self, cwd: &Path, installable: &str) -> Result<String, NixFailure> {
        let args = ["eval", "--raw", "--no-update-lock-file", installable];
        let output = Self::run_raw_command(cwd, &args, false)?;
        let (stdout, _) = check_command_output(|| format_command("nix", &args), &output, None)?;
        Ok(stdout.trim().to_string())
    }

    fn dry_run_installables(
        &self,
        cwd: &Path,
        installables: &[String],
    ) -> Result<DryRunPlan, NixFailure> {
        if installables.is_empty() {
            return Ok(DryRunPlan::default());
        }
        let mut args = Vec::with_capacity(5 + installables.len());
        args.extend([
            "build",
            "--dry-run",
            "--no-update-lock-file",
            "--log-format",
            "raw",
        ]);
        args.extend(installables.iter().map(String::as_str));
        let output = Self::run_raw_command(cwd, &args, false)?;
        let (_, stderr) = check_command_output(|| format_command("nix", &args), &output, None)?;
        Ok(parse_dry_run_output(&stderr))
    }

    fn configured_substituters(&self, cwd: &Path) -> Vec<String> {
        let mut urls = Vec::new();
        let mut seen = HashSet::new();
        for key in ["substituters", "extra-substituters"] {
            let args = ["config", "show", key];
            let Ok(output) = Self::run_raw_command(cwd, &args, false) else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            let stdout = output.stdout_lossy();
            for token in stdout.split_whitespace() {
                if !token.is_empty() && !seen.contains(token) {
                    let owned = token.to_owned();
                    seen.insert(owned.clone());
                    urls.push(owned);
                }
            }
        }
        if urls.is_empty() {
            urls.push(remote_cache::DEFAULT_REMOTE_CACHE.to_string());
        }
        urls
    }

    fn missing_remote_path(
        &self,
        cwd: &Path,
        installable: &str,
        store_urls: &[String],
    ) -> Result<Option<String>, NixFailure> {
        remote_cache::missing_remote_path(self, cwd, installable, store_urls)
    }

    fn build_no_link(
        &self,
        cwd: &Path,
        installable: &str,
        build_command: Option<&[String]>,
        stream_output: bool,
    ) -> Result<(), NixFailure> {
        let (bin, args) = resolve_build_invocation(build_command, installable, stream_output);
        let output = run_process(cwd, &bin, &args, stream_output)?;
        check_command_output(|| format_command(&bin, &args), &output, None).map(|_| ())
    }

    fn flake_check(&self, cwd: &Path, stream_output: bool) -> Result<(), NixFailure> {
        let args = ["flake", "check", "--no-update-lock-file"];
        let output = Self::run_raw_command(cwd, &args, stream_output)?;
        check_command_output(|| format_command("nix", &args), &output, None).map(|_| ())
    }

    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String> {
        drvs.iter()
            .filter(|path| !is_trivial_local_drv(path))
            .cloned()
            .collect()
    }
}

fn spec_installable(target: &TargetConfig) -> Option<String> {
    match target.target_type {
        TargetType::Nixos | TargetType::Darwin | TargetType::HomeManager => Some(format!(
            ".#{}.config.programs.nfu._internal.spec",
            target.attr
        )),
        TargetType::FlakeAttr => None,
    }
}

fn run_process<S: AsRef<str>>(
    cwd: &Path,
    bin: &str,
    args: &[S],
    stream_output: bool,
) -> Result<CommandOutput, NixFailure> {
    run_command(cwd, bin, args.iter().map(S::as_ref), stream_output)
        .map_err(|error| process_error_to_failure(bin, args, error))
}

fn process_error_to_failure<S: AsRef<str>>(
    bin: &str,
    args: &[S],
    error: ProcessError,
) -> NixFailure {
    let command = format_command(bin, args);
    let (kind, summary) = match error {
        ProcessError::Interrupted { .. } => (
            NixFailureKind::Interrupted,
            "execution interrupted".to_string(),
        ),
        other => (NixFailureKind::EvalOrBuildFailure, other.to_string()),
    };
    NixFailure {
        kind,
        command,
        exit_code: None,
        stdout: String::new(),
        stderr: summary.clone(),
        summary,
    }
}

pub(crate) fn format_command<S: AsRef<str>>(bin: &str, args: &[S]) -> String {
    let total_len = bin.len() + args.iter().map(|arg| arg.as_ref().len() + 1).sum::<usize>();
    let mut command = String::with_capacity(total_len);
    command.push_str(bin);
    for arg in args {
        command.push(' ');
        command.push_str(arg.as_ref());
    }
    command
}

pub(crate) fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let needle = needle_lower.as_bytes();
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

pub(crate) fn starts_with_ascii_ci(haystack: &str, prefix_lower: &str) -> bool {
    haystack
        .as_bytes()
        .get(..prefix_lower.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix_lower.as_bytes()))
}

pub(crate) fn ends_with_ascii_ci(haystack: &str, suffix_lower: &str) -> bool {
    haystack
        .len()
        .checked_sub(suffix_lower.len())
        .and_then(|start| haystack.as_bytes().get(start..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix_lower.as_bytes()))
}

fn is_network_error_text(text: &str) -> bool {
    NETWORK_ERROR_PATTERNS
        .iter()
        .any(|pattern| contains_ascii_ci(text, pattern))
        || (contains_ascii_ci(text, "substituter") && contains_ascii_ci(text, "failed"))
}

pub(crate) fn check_command_output(
    command: impl FnOnce() -> String,
    output: &CommandOutput,
    fallback_summary: Option<&str>,
) -> Result<(String, String), NixFailure> {
    let stdout = output.stdout_lossy();
    let stderr = output.stderr_lossy();
    let network_error = is_network_error_text(&stderr)
        || is_network_error_text(&stdout)
        || ((contains_ascii_ci(&stdout, "substituter")
            || contains_ascii_ci(&stderr, "substituter"))
            && (contains_ascii_ci(&stdout, "failed") || contains_ascii_ci(&stderr, "failed")));
    if network_error {
        let summary = first_meaningful_line(&stderr)
            .or_else(|| first_meaningful_line(&stdout))
            .or_else(|| fallback_summary.map(str::to_string))
            .unwrap_or_else(|| "network or binary cache error".to_string());
        return Err(NixFailure {
            kind: NixFailureKind::NetworkInconclusive,
            command: command(),
            exit_code: output.status.code(),
            stdout,
            stderr,
            summary,
        });
    }
    if !output.status.success() {
        let summary = first_meaningful_line(&stderr)
            .or_else(|| first_meaningful_line(&stdout))
            .or_else(|| fallback_summary.map(str::to_string))
            .unwrap_or_else(|| format!("command exited with {:?}", output.status.code()));
        return Err(NixFailure {
            kind: NixFailureKind::EvalOrBuildFailure,
            command: command(),
            exit_code: output.status.code(),
            stdout,
            stderr,
            summary,
        });
    }
    Ok((stdout, stderr))
}

fn first_meaningful_line(text: &str) -> Option<String> {
    if let Some(warning) = text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("warning: unable to download"))
    {
        return Some(warning.to_string());
    }
    let lines = text.lines().map(str::trim);
    let mut failures = lines.clone().filter(|line| {
        line.starts_with("error:")
            && (line.contains("builder for ")
                || line.contains("Cannot build ")
                || line.contains("dependencies of derivation"))
    });
    if let Some(root) = failures.next() {
        let mut summary = root.to_string();
        for line in lines
            .filter(|line| {
                let line = line.trim_start_matches(['>', ' ']);
                line.starts_with("FAILED ") || line.starts_with("E ") || line.contains("Error: ")
            })
            .take(3)
        {
            let _ = write!(summary, " | {}", line.trim_start_matches(['>', ' ']));
        }
        for dependency in failures.take(8) {
            let _ = write!(summary, " -> {}", dependency.trim_start_matches("error: "));
        }
        return Some(summary);
    }
    if let Some(error) = text.lines().map(str::trim).rev().find(|line| {
        line.strip_prefix("error:")
            .is_some_and(|rest| !rest.trim().is_empty())
    }) {
        return Some(error.to_string());
    }
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && *line != "error:")
        .or_else(|| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .map(str::to_string)
}

fn unmatched_flake_input_warning(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| {
            contains_ascii_ci(line, "does not match any input of this flake")
                || (contains_ascii_ci(line, "input '") && contains_ascii_ci(line, "does not exist"))
        })
        .map(str::to_string)
}

fn parse_failure(command: &str, stdout: String, summary: String) -> NixFailure {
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
    let mut output = String::with_capacity(value.len() + 2);
    output.push('"');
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

    #[test]
    fn extracts_root_cause_from_multiline_nix_error() {
        let trace = "\
error:
       … while evaluating the attribute '_module.args'
         at /nix/store/abc-source/nixos/lib/eval-config.nix:112:16:

       error: The option `programs.nfu.fallback.allowStable' does not exist.

       Did you mean `programs.nfu.fallback.allowSecondary'?
";
        assert_eq!(
            first_meaningful_line(trace).as_deref(),
            Some("error: The option `programs.nfu.fallback.allowStable' does not exist.")
        );
        assert_eq!(
            first_meaningful_line("error: legacy single-line error\n").as_deref(),
            Some("error: legacy single-line error")
        );
        assert_eq!(
            first_meaningful_line(
                "error:\nwarning: unable to download 'https://cache.nixos.org/a': timeout\n"
            )
            .as_deref(),
            Some("warning: unable to download 'https://cache.nixos.org/a': timeout")
        );
    }

    #[test]
    fn detects_unmatched_flake_input_warning() {
        assert_eq!(
            unmatched_flake_input_warning(
                "warning: 'bogus' does not match any input of this flake\n"
            )
            .as_deref(),
            Some("warning: 'bogus' does not match any input of this flake")
        );
        assert!(unmatched_flake_input_warning("warning: updating lock file\n").is_none());
    }
}
