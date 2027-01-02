use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::lockfile::FlakeLock;
use crate::policy::{
    CacheUrl, DiscoveredPackages, ManagedPackage, PackagesConfig, TargetConfig, TargetType,
};
use crate::resolution::{
    BuildOutput, BuildProbePort, DryRunPlan, FlakeInspectorPort, Inspection, NixFailure,
    NixFailureKind, PackageDiscoveryPort, PackageQuery,
};
use crate::shared::process::{CommandOutput, ProcessError, run_command};

mod discovery;
mod dry_run;
mod inspect;
mod realize;
mod releases;
mod remote_cache;

use dry_run::{is_trivial_local_drv, parse_dry_run_output};
pub(crate) use releases::S3ReleaseArchiveAdapter;
use remote_cache::RemoteCacheMemo;

const LOCKED_METADATA: [&str; 5] = ["flake", "metadata", "--json", "--no-update-lock-file", "."];

/// What Nix reports about its own machine, which says nothing about a package.
const MACHINE_ERROR_PATTERNS: &[&str] = &[
    "cannot connect to socket at",
    "database or disk is full",
    "no space left on device",
];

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

/// What git and ssh print when they wanted to prompt and had no terminal.
const PROMPT_PATTERNS: &[&str] = &[
    "could not read username",
    "could not read password",
    "terminal prompts disabled",
    "permission denied (publickey",
    "host key verification failed",
    "read_passphrase:",
];

/// What git and Nix say when a remote did not let them read it. A private
/// repository and one that is gone look the same.
const GIT_REMOTE_PATTERNS: &[&str] = &[
    "could not read from remote repository",
    "failed to fetch git repository",
];

/// What git says when the remote answered and does not have what was asked.
const GIT_REF_PATTERNS: &[&str] = &["couldn't find remote ref", "not our ref"];

const PROMPT_HINT: &str = "nfu never prompts for credentials: load your SSH key into ssh-agent, configure a Git credential helper, or set 'access-tokens' for Nix";

#[derive(Debug, Default)]
pub(crate) struct NixCliAdapter {
    pub(crate) remote_cache_memo: RefCell<RemoteCacheMemo>,
}

// Only remote metadata probes use these Nix network settings. Builds may run IFD.
const REMOTE_METADATA_OPTIONS: [&str; 6] = [
    "--option",
    "connect-timeout",
    "15",
    "--option",
    "stalled-download-timeout",
    "60",
];

fn strip_access_tokens_from_config_json(stdout: &[u8]) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<Value>(stdout) else {
        return stdout.to_vec();
    };
    if let Some(map) = value.as_object_mut() {
        map.remove("access-tokens");
        map.remove("extra-access-tokens");
        if let Ok(encoded) = serde_json::to_vec(&value) {
            return encoded;
        }
    }
    stdout.to_vec()
}

fn strip_access_tokens_from_nix_config(raw: &str) -> String {
    raw.lines()
        .filter(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return true;
            }
            let key = trimmed.split(['=', ' ', '\t']).next().unwrap_or_default();
            !matches!(key, "access-tokens" | "extra-access-tokens")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl NixCliAdapter {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

/// Access tokens are left out, because rotating one changes no result.
fn settings_fingerprint(cwd: &Path) -> Result<String, NixFailure> {
    let mut hash = blake3::Hasher::new();
    let mut add = |bytes: &[u8]| {
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    for args in [&["config", "show", "--json"][..], &["--version"][..]] {
        let output = run_process(cwd, "nix", args, false)?;
        if !output.status.success() {
            return Err(NixFailure::validation(
                format_command("nix", args),
                "could not fingerprint Nix evaluation settings",
            ));
        }
        // This can include access tokens and credentials. Only the digest
        // leaves this adapter, even when the command fails.
        if args[0] == "config" {
            add(&strip_access_tokens_from_config_json(&output.stdout));
        } else {
            add(&output.stdout);
        }
    }
    for name in [
        "NIX_CONFIG",
        "NIX_PATH",
        "NIX_REMOTE",
        "NIX_USER_CONF_FILES",
        "NIX_CONF_DIR",
        "NIX_SSL_CERT_FILE",
        "NIXPKGS_CONFIG",
        "NIXPKGS_ALLOW_BROKEN",
        "NIXPKGS_ALLOW_INSECURE",
        "NIXPKGS_ALLOW_UNFREE",
        "NIXPKGS_ALLOW_UNSUPPORTED_SYSTEM",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "PATH",
    ] {
        add(name.as_bytes());
        if let Some(value) = env::var_os(name) {
            add(b"present");
            if name == "NIX_CONFIG" {
                let stripped = strip_access_tokens_from_nix_config(&value.to_string_lossy());
                add(stripped.as_bytes());
            } else {
                add(value.as_encoded_bytes());
            }
        } else {
            add(b"absent");
        }
    }
    let data_dir = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    if let Some(contents) =
        data_dir.and_then(|dir| fs::read(dir.join("nix/trusted-settings.json")).ok())
    {
        add(&contents);
    }
    Ok(hash.finalize().to_hex().to_string())
}

/// Runs `nix` and reads the JSON that it answers.
fn nix_json<T: DeserializeOwned>(
    cwd: &Path,
    args: &[&str],
    network_mode: NetworkCheckMode,
) -> Result<T, NixFailure> {
    let command = || format_command("nix", args);
    let output = run_process(cwd, "nix", args, false)?;
    let (stdout, _) = check_command_output(command, &output, None, network_mode)?;
    serde_json::from_str(&stdout).map_err(|error| NixFailure::unreadable(command(), stdout, error))
}

fn eval_json(cwd: &Path, installable: &str, apply: Option<&str>) -> Result<Value, NixFailure> {
    let mut args = Vec::with_capacity(if apply.is_some() { 6 } else { 4 });
    args.extend(["eval", "--json", "--no-update-lock-file", installable]);
    if let Some(expression) = apply {
        args.push("--apply");
        args.push(expression);
    }
    nix_json(cwd, &args, NetworkCheckMode::AlsoWarnOnSuccess)
}

fn nfu_output(cwd: &Path) -> Result<Option<Value>, NixFailure> {
    // Without the leading dot, Nix would find a package named `nfu` first.
    let error = match eval_json(cwd, ".#.nfu", None) {
        Ok(output) => return Ok(Some(output)),
        Err(error) => error,
    };
    if error.aborts_resolution() || !contains_ascii_ci(&error.stderr, "does not provide attribute")
    {
        return Err(error);
    }
    // Nix says the same when the outputs function itself fails, and then this
    // fails too, with the reason.
    match eval_json(cwd, ".#.", Some("outputs: outputs ? nfu"))? {
        Value::Bool(false) => Ok(None),
        _ => Err(error),
    }
}

/// A Nix error can quote a value of the output, such as a cache URL.
fn without_url_credentials(mut failure: NixFailure) -> NixFailure {
    let redactor = CacheUrl::nixos_org();
    for text in [
        &mut failure.stdout,
        &mut failure.stderr,
        &mut failure.summary,
    ] {
        *text = redactor.redact_in(text);
    }
    failure
}

impl FlakeInspectorPort for NixCliAdapter {
    fn flake_nfu_output(&self, cwd: &Path) -> Result<Option<Value>, NixFailure> {
        nfu_output(cwd).map_err(without_url_credentials)
    }

    fn flake_show_json(&self, cwd: &Path) -> Result<Value, NixFailure> {
        let args = ["flake", "show", "--json", "--no-update-lock-file", "."];
        nix_json(cwd, &args, NetworkCheckMode::AlsoWarnOnSuccess)
    }

    fn flake_attr_names(&self, cwd: &Path, attr: &str) -> Result<Vec<String>, NixFailure> {
        let args = [
            "eval",
            "--json",
            "--no-update-lock-file",
            &format!(".#{attr}"),
            "--apply",
            "builtins.attrNames",
        ];
        nix_json(cwd, &args, NetworkCheckMode::AlsoWarnOnSuccess)
    }

    fn flake_update(&self, cwd: &Path, inputs: &[String]) -> Result<(), NixFailure> {
        // Nix reports a lock that it did not write only with `warn-dirty` on.
        let mut args = Vec::with_capacity(6 + inputs.len());
        args.extend(["flake", "update", "--option", "warn-dirty", "true"]);
        if !inputs.is_empty() {
            args.push("--");
            args.extend(inputs.iter().map(String::as_str));
        }
        let mut output = run_process(cwd, "nix", &args, false)?;
        output.stderr = without_dirty_warning(&output.stderr, cwd);
        let (stdout, stderr) = check_command_output(
            || format_command("nix", &args),
            &output,
            None,
            NetworkCheckMode::AlsoWarnOnSuccess,
        )?;
        let problem = unmatched_flake_input_warning(&stderr).or_else(|| {
            unlocked_input(&stderr).map(|input| {
                format!(
                    "Nix did not write flake.lock, because the input '{input}' is not locked, \
                     usually for having uncommitted changes; commit them there, or update the \
                     other inputs by name with --input, which needs flake.lock to have this one"
                )
            })
        });
        if let Some(summary) = problem {
            return Err(NixFailure {
                kind: NixFailureKind::EvalOrBuildFailure,
                command: format_command("nix", &args),
                exit_code: output.status.code(),
                stdout,
                stderr,
                summary,
            });
        }
        Ok(())
    }

    fn flake_uses_submodules(&self, cwd: &Path) -> Result<bool, NixFailure> {
        // Read the file itself: evaluating the flake would already fail in a
        // worktree without the submodules.
        let args = [
            "eval",
            "--json",
            "--file",
            "./flake.nix",
            "--apply",
            "flake: flake.inputs.self.submodules or false",
        ];
        nix_json(cwd, &args, NetworkCheckMode::OnFailureOnly)
    }

    fn settings_fingerprint(&self, cwd: &Path) -> Result<String, NixFailure> {
        settings_fingerprint(cwd)
    }

    fn check_locked_inputs(&self, cwd: &Path) -> Result<(), NixFailure> {
        let output = run_process(cwd, "nix", &LOCKED_METADATA, false)?;
        let command = || format_command("nix", &LOCKED_METADATA);
        check_command_output(command, &output, None, NetworkCheckMode::AlsoWarnOnSuccess)
            .map(|_| ())
            .map_err(|mut error| {
                if error.stderr.contains("requires lock file changes")
                    && let Some(changes) = changed_input_names(cwd)
                {
                    let _ = write!(error.summary, " ({changes})");
                }
                error
            })
    }
}

impl PackageDiscoveryPort for NixCliAdapter {
    fn discovery_fingerprint(&self) -> String {
        let mut hash = blake3::Hasher::new();
        hash.update(env!("CARGO_PKG_VERSION").as_bytes());
        hash.update(b"\0");
        hash.update(discovery::DISCOVERY_NIX.as_bytes());
        hash.update(discovery::CHANNEL_PKGS_NIX.as_bytes());
        hash.update(inspect::INSPECT_NIX.as_bytes());
        hash.finalize().to_hex().to_string()
    }

    fn preflight_target_eval(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure> {
        if let Some(pkgs_root) = target.pkgs_attr_root() {
            let value = eval_json(cwd, &pkgs_root, Some("builtins.isAttrs"))?;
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
            self.check_locked_inputs(cwd)
        }
    }

    fn check_package_set(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure> {
        inspect::check_package_set(cwd, target)
    }

    fn check_target(&self, cwd: &Path, target: &TargetConfig) -> Result<(), NixFailure> {
        inspect::check_target(cwd, target)
    }

    fn try_eval_module_spec(
        &self,
        cwd: &Path,
        target: &TargetConfig,
    ) -> Result<Option<Value>, NixFailure> {
        if target.target_type == TargetType::FlakeAttr {
            return Ok(None);
        }
        // `or null` covers a configuration without the module. Every failure is
        // an error of the configuration, even when its text names a missing
        // attribute, and must not pass for a target without the module.
        let spec = eval_json(
            cwd,
            &format!(".#{}", target.attr),
            Some("target: target.config.programs.nfu._internal.spec or null"),
        )?;
        Ok((!spec.is_null()).then_some(spec))
    }

    fn discover_packages_auto_standalone(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        primary_input: &str,
        packages_cfg: &PackagesConfig,
    ) -> Result<DiscoveredPackages, NixFailure> {
        discovery::discover_packages_auto_standalone(cwd, target, primary_input, packages_cfg)
    }

    fn resolve_explicit_packages(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        packages_cfg: &PackagesConfig,
        discovered_checks: &BTreeMap<String, String>,
        unevaluable: &[String],
    ) -> Result<Vec<ManagedPackage>, NixFailure> {
        discovery::resolve_explicit_packages(
            cwd,
            target,
            packages_cfg,
            discovered_checks,
            unevaluable,
        )
    }
}

impl BuildProbePort for NixCliAdapter {
    fn eval_raw(&self, cwd: &Path, installable: &str) -> Result<String, NixFailure> {
        let args = ["eval", "--raw", "--no-update-lock-file", installable];
        let output = run_process(cwd, "nix", &args, false)?;
        let (stdout, _) = check_command_output(
            || format_command("nix", &args),
            &output,
            None,
            NetworkCheckMode::AlsoWarnOnSuccess,
        )?;
        Ok(stdout.trim().to_string())
    }

    fn eval_package(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        attr: &str,
    ) -> Result<(), NixFailure> {
        inspect::eval_package(cwd, target, attr)
    }

    fn inspect_packages(
        &self,
        cwd: &Path,
        target: &TargetConfig,
        packages: &[PackageQuery],
    ) -> Result<Vec<Inspection>, NixFailure> {
        inspect::inspect_packages(cwd, target, packages)
    }

    fn dry_run_installables(
        &self,
        cwd: &Path,
        installables: &[String],
    ) -> Result<DryRunPlan, NixFailure> {
        if installables.is_empty() {
            return Ok(DryRunPlan::default());
        }
        let mut args = Vec::with_capacity(6 + installables.len());
        args.extend([
            "build",
            "--dry-run",
            "--json",
            "--no-update-lock-file",
            "--log-format",
            "raw",
        ]);
        args.extend(installables.iter().map(String::as_str));
        let output = run_process(cwd, "nix", &args, false)?;
        let (stdout, stderr) = check_command_output(
            || format_command("nix", &args),
            &output,
            None,
            NetworkCheckMode::AlsoWarnOnSuccess,
        )?;
        let mut plan = parse_dry_run_output(&stderr);
        plan.output_paths = dry_run::requested_output_paths(&stdout);
        Ok(plan)
    }

    fn missing_remote_path(
        &self,
        cwd: &Path,
        installable: &str,
        cache: &CacheUrl,
    ) -> Result<Option<String>, NixFailure> {
        remote_cache::missing_remote_path(self, cwd, installable, cache)
    }

    fn build_target(
        &self,
        cwd: &Path,
        installable: &str,
        temporary_out_link: &Path,
        build_command: Option<&[String]>,
        verbose: bool,
    ) -> Result<Vec<BuildOutput>, NixFailure> {
        realize::build_target(cwd, installable, temporary_out_link, build_command, verbose)
    }

    fn realize_packages(
        &self,
        cwd: &Path,
        installables: &[String],
        temporary_out_link: &Path,
        binary_only: bool,
        verbose: bool,
    ) -> Result<(), NixFailure> {
        realize::realize_packages(cwd, installables, temporary_out_link, binary_only, verbose)
    }

    fn publish_output_links(
        &self,
        cwd: &Path,
        absolute_out_link: &Path,
        outputs: &[BuildOutput],
    ) -> Result<Vec<String>, NixFailure> {
        realize::publish_output_links(cwd, absolute_out_link, outputs)
    }

    fn flake_check(&self, cwd: &Path, stream_output: bool) -> Result<(), NixFailure> {
        let args = ["flake", "check", "--no-update-lock-file"];
        let output = run_process(cwd, "nix", &args, stream_output)?;
        check_command_output(
            || format_command("nix", &args),
            &output,
            None,
            NetworkCheckMode::OnFailureOnly,
        )
        .map(|_| ())
    }

    fn filter_non_trivial_drvs(&self, drvs: &[String]) -> Vec<String> {
        drvs.iter()
            .filter(|path| !is_trivial_local_drv(path))
            .cloned()
            .collect()
    }

    fn affected_package_drvs(
        &self,
        package_drvs: &[String],
        non_trivial_drvs: &[String],
    ) -> HashSet<String> {
        dry_run::affected_package_drvs(package_drvs, non_trivial_drvs)
    }
}

fn changed_input_names(cwd: &Path) -> Option<String> {
    let flake_lock: FlakeLock = fs::read_to_string(cwd.join("flake.lock"))
        .ok()?
        .parse()
        .ok()?;
    let declared = r#"flake: builtins.attrNames (builtins.removeAttrs ((builtins.functionArgs flake.outputs) // (flake.inputs or {})) [ "self" ])"#;
    let args = [
        "eval",
        "--json",
        "--file",
        "./flake.nix",
        "--apply",
        declared,
    ];
    let metadata = run_process(cwd, "nix", &args, false).ok()?;
    if !metadata.status.success() {
        return None;
    }
    let declared: BTreeSet<String> = serde_json::from_slice(&metadata.stdout).ok()?;
    let locked: BTreeSet<_> = flake_lock.root_input_names().into_iter().collect();
    let changes = declared
        .symmetric_difference(&locked)
        .map(|input| format!("'{input}'"))
        .collect::<Vec<_>>();
    (!changes.is_empty()).then(|| format!("changed inputs: {}", changes.join(", ")))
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
        timeout @ ProcessError::OutputDrainTimeout { .. } => {
            (NixFailureKind::OutputDrainTimeout, timeout.to_string())
        }
        error @ (ProcessError::Spawn { .. }
        | ProcessError::Io { .. }
        | ProcessError::ReaderPanicked { .. }) => {
            (NixFailureKind::Infrastructure, error.to_string())
        }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NetworkCheckMode {
    OnFailureOnly,
    AlsoWarnOnSuccess,
}

fn matches_any(line: &str, patterns: &[&str]) -> bool {
    patterns
        .iter()
        .any(|pattern| contains_ascii_ci(line, pattern))
}

/// Whether a builder printed `line`. Nix quotes its log after `>`, and shows it
/// live after the name of the derivation, as in `hello> checking`.
fn is_builder_line(line: &str) -> bool {
    line.split_once('>').is_some_and(|(name, rest)| {
        (rest.is_empty() || rest.starts_with(' ')) && !name.contains([' ', ':', '\'', '<'])
    })
}

/// Whether git could not read a remote, which leaves open what it has.
fn is_git_remote_unreadable(stderr: &str) -> bool {
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !is_builder_line(line));
    let says = |patterns| lines.clone().any(|line| matches_any(line, patterns));
    (says(GIT_REMOTE_PATTERNS) && !says(GIT_REF_PATTERNS))
        || lines.any(|line| matches_any(line, PROMPT_PATTERNS))
}

fn line_matches_network_error(line: &str) -> bool {
    matches_any(line, NETWORK_ERROR_PATTERNS)
        || (contains_ascii_ci(line, "substituter") && contains_ascii_ci(line, "failed"))
}

/// Drops the messages that Nix retried, each from its `warning:` or `error:`
/// head through the line with the retry note. Only what happened after the last
/// attempt says something about the run.
fn without_retried_messages(stderr: &str) -> String {
    let mut kept = Vec::new();
    let mut head = None;
    for line in stderr.lines() {
        let text = line.trim();
        if starts_with_ascii_ci(text, "warning:") || starts_with_ascii_ci(text, "error:") {
            head = Some(kept.len());
        }
        kept.push(line);
        // Nix writes `; retrying in N ms (attempt I/M)`. A builder can print
        // anything: lines Nix quotes start with `>`, live ones with its name.
        if !is_builder_line(text)
            && text.contains("; retrying in ")
            && text.contains(" ms (attempt ")
            && let Some(start) = head.take()
        {
            kept.truncate(start);
        }
    }
    kept.join("\n")
}

fn has_nix_network_diagnostic(stderr: &str, stdout: &str, exit_zero: bool) -> bool {
    if exit_zero {
        return stderr.lines().map(str::trim).any(|line| {
            (starts_with_ascii_ci(line, "warning:") || starts_with_ascii_ci(line, "error:"))
                && line_matches_network_error(line)
        });
    }
    let stderr_matches = stderr
        .lines()
        .map(str::trim)
        .any(|line| !is_builder_line(line) && line_matches_network_error(line));
    if stderr_matches {
        return true;
    }
    stderr.trim().is_empty()
        && stdout
            .lines()
            .map(str::trim)
            .any(|line| !is_builder_line(line) && line_matches_network_error(line))
}

pub(crate) fn check_command_output(
    command: impl FnOnce() -> String,
    output: &CommandOutput,
    fallback_summary: Option<&str>,
    network_mode: NetworkCheckMode,
) -> Result<(String, String), NixFailure> {
    let stdout = output.stdout_lossy();
    let stderr = output.stderr_lossy();
    // No exit code means a signal ended the command, whatever it had printed.
    if output.status.code().is_none() {
        return Err(NixFailure {
            kind: NixFailureKind::Infrastructure,
            command: command(),
            exit_code: None,
            summary: format!("command was killed ({})", output.status),
            stdout,
            stderr,
        });
    }
    // Only Nix's own `error:` lines: a builder's are quoted after `>` or follow
    // its name. This wins over a network diagnostic.
    if !output.status.success()
        && let Some(line) = stderr
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("error:") && matches_any(line, MACHINE_ERROR_PATTERNS))
    {
        return Err(NixFailure {
            kind: NixFailureKind::Infrastructure,
            command: command(),
            exit_code: output.status.code(),
            summary: line.to_owned(),
            stdout,
            stderr,
        });
    }
    if !output.status.success()
        && let Some(line) = stderr.lines().map(str::trim).find(|line| {
            line.contains("allow-import-from-derivation") && line.contains("is disabled")
        })
    {
        return Err(NixFailure {
            kind: NixFailureKind::ImportFromDerivationDisabled,
            command: command(),
            exit_code: output.status.code(),
            summary: line.to_owned(),
            stdout,
            stderr,
        });
    }
    let with_prompt_hint = |mut summary: String| {
        let wanted_prompt = !output.status.success()
            && stderr
                .lines()
                .map(str::trim)
                .any(|line| !is_builder_line(line) && matches_any(line, PROMPT_PATTERNS));
        if wanted_prompt {
            let _ = write!(summary, " ({PROMPT_HINT})");
        }
        summary
    };
    let check_network =
        !output.status.success() || network_mode == NetworkCheckMode::AlsoWarnOnSuccess;
    // Classify and summarize without them; the failure keeps the full text.
    let diagnostics = without_retried_messages(&stderr);
    let network_error = check_network
        && (has_nix_network_diagnostic(&diagnostics, &stdout, output.status.success())
            || !output.status.success() && is_git_remote_unreadable(&diagnostics));
    if network_error {
        let summary = first_meaningful_line(&diagnostics)
            .or_else(|| first_meaningful_line(&stdout))
            .or_else(|| fallback_summary.map(str::to_string))
            .unwrap_or_else(|| "network or binary cache error".to_string());
        return Err(NixFailure {
            kind: NixFailureKind::NetworkInconclusive,
            command: command(),
            exit_code: output.status.code(),
            summary: with_prompt_hint(summary),
            stdout,
            stderr,
        });
    }
    if !output.status.success() {
        let summary = first_meaningful_line(&diagnostics)
            .or_else(|| first_meaningful_line(&stdout))
            .or_else(|| fallback_summary.map(str::to_string))
            .unwrap_or_else(|| format!("command exited with {:?}", output.status.code()));
        return Err(NixFailure {
            kind: NixFailureKind::EvalOrBuildFailure,
            command: command(),
            exit_code: output.status.code(),
            summary: with_prompt_hint(summary),
            stdout,
            stderr,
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

/// The input for which Nix gave up on writing `flake.lock` while still exiting
/// successfully, so that the old pins would pass for unchanged.
fn unlocked_input(stderr: &str) -> Option<&str> {
    stderr.lines().find_map(|line| {
        let flake = line
            .trim()
            .strip_prefix("warning: not writing lock file of flake ")?;
        let (_, input) = flake.split_once(" because it has an unlocked input ('")?;
        input.strip_suffix("')")
    })
}

/// Drops what `warn-dirty` says about nfu's own worktree, which holds the
/// uncommitted changes of the checkout.
fn without_dirty_warning(stderr: &[u8], worktree: &Path) -> Vec<u8> {
    let root = fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
    let warning = format!("warning: Git tree '{}' is dirty", root.display());
    stderr
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| line.trim_ascii_end() != warning.as_bytes())
        .flatten()
        .copied()
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_network_warning_only_on_nix_stderr_diagnostics() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        let make_output = |code: i32, stdout: &str, stderr: &str| CommandOutput {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };

        // Exit 0 Nix warning on stderr triggers NetworkInconclusive in AlsoWarnOnSuccess mode.
        let warn_out = make_output(
            0,
            "",
            "warning: unable to download 'https://cache.nixos.org/abc.narinfo': Couldn't resolve host name (6)\n",
        );
        let err = check_command_output(
            || "nix build --dry-run".to_owned(),
            &warn_out,
            None,
            NetworkCheckMode::AlsoWarnOnSuccess,
        )
        .unwrap_err();
        assert_eq!(err.kind, NixFailureKind::NetworkInconclusive);

        // Exit 0 in OnFailureOnly (e.g. build_target / flake_check) ignores stderr/stdout logs.
        let ok_build = make_output(
            0,
            "http error 500\nsubstituter failed\n",
            "> test_connection_timed_out ... ok\nwarning: http error 500\n",
        );
        assert!(
            check_command_output(
                || "nix flake check".to_owned(),
                &ok_build,
                None,
                NetworkCheckMode::OnFailureOnly,
            )
            .is_ok()
        );

        // Exit 0 in AlsoWarnOnSuccess ignores stdout, builder `>` lines, and split-line `substituter`/`failed`.
        let ok_eval = make_output(
            0,
            "{\"desc\":\"http error 500 failed to connect substituter failed\"}",
            "> running test_failed_to_connect\nsubstituter info\nbuild failed\n",
        );
        assert!(
            check_command_output(
                || "nix eval --json".to_owned(),
                &ok_eval,
                None,
                NetworkCheckMode::AlsoWarnOnSuccess,
            )
            .is_ok()
        );

        // Exit 1 with builder test failure containing network substring is NOT NetworkInconclusive,
        // while a real Nix error on stderr IS NetworkInconclusive.
        let test_fail = make_output(
            1,
            "",
            "error: builder for '/nix/store/x.drv' failed with exit code 1\n> E ConnectionError: failed to connect\n",
        );
        let err_det = check_command_output(
            || "nix flake check".to_owned(),
            &test_fail,
            None,
            NetworkCheckMode::OnFailureOnly,
        )
        .unwrap_err();
        assert_eq!(err_det.kind, NixFailureKind::EvalOrBuildFailure);

        let real_net = make_output(
            1,
            "",
            "error: unable to download 'https://cache.nixos.org/a'\n",
        );
        let err_net = check_command_output(
            || "nix build".to_owned(),
            &real_net,
            None,
            NetworkCheckMode::OnFailureOnly,
        )
        .unwrap_err();
        assert_eq!(err_net.kind, NixFailureKind::NetworkInconclusive);
    }

    /// Classifies a real Nix run recorded under `tests/fixtures/nix-output`.
    fn classify(code: i32, stderr: &str) -> Result<(), NixFailureKind> {
        check(code, stderr).map_err(|error| error.kind)
    }

    fn check(code: i32, stderr: &str) -> Result<(), NixFailure> {
        use std::os::unix::process::ExitStatusExt;

        let output = CommandOutput {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        check_command_output(
            || "nix build --dry-run".to_owned(),
            &output,
            None,
            NetworkCheckMode::AlsoWarnOnSuccess,
        )
        .map(|_| ())
    }

    macro_rules! nix_output {
        ($name:literal) => {
            include_str!(concat!(
                "../../tests/fixtures/nix-output/",
                $name,
                ".stderr"
            ))
        };
    }

    #[test]
    fn reads_the_build_plan_from_real_nix_output() {
        let stderr = nix_output!("build-plan");
        assert_eq!(classify(0, stderr), Ok(()));
        let plan = parse_dry_run_output(stderr);
        assert_eq!(plan.will_be_built.len(), 1, "{stderr}");
        assert!(plan.will_be_built[0].ends_with("-nfu-fixture-plan.drv"));
    }

    #[test]
    fn treats_real_cache_failures_as_inconclusive() {
        for (code, stderr) in [
            (0, nix_output!("cache-failed-exit-0")),
            (0, nix_output!("cache-failed-exit-0-multi-line")),
            (1, nix_output!("cache-failed-exit-1")),
            (1, nix_output!("http-401")),
        ] {
            assert_eq!(
                classify(code, stderr),
                Err(NixFailureKind::NetworkInconclusive),
                "{stderr}"
            );
        }
    }

    #[test]
    fn a_git_remote_that_cannot_be_read_says_nothing_about_the_package() {
        for stderr in [
            nix_output!("git-publickey"),
            nix_output!("git-unknown-host"),
            nix_output!("git-private-https"),
        ] {
            let failure = check(1, stderr).expect_err("git failure");
            assert_eq!(
                failure.kind,
                NixFailureKind::NetworkInconclusive,
                "{stderr}"
            );
            assert!(
                failure.summary.contains("Failed to fetch git repository"),
                "{}",
                failure.summary
            );
        }
        // The remote answered: it does not have the branch.
        assert_eq!(
            classify(1, nix_output!("git-missing-ref")),
            Err(NixFailureKind::EvalOrBuildFailure)
        );
        // What the git of a builder says is about the package.
        for prefix in ["       > ", "source> "] {
            let quoted: String = nix_output!("git-publickey")
                .lines()
                .map(|line| format!("{prefix}{line}\n"))
                .collect();
            let stderr = [nix_output!("builder-failure"), &quoted].concat();
            let failure = check(1, &stderr).expect_err("builder failure");
            assert_eq!(failure.kind, NixFailureKind::EvalOrBuildFailure, "{stderr}");
            assert!(!failure.summary.contains(PROMPT_HINT));
        }
    }

    #[test]
    fn ignores_downloads_that_real_nix_retried_and_recovered() {
        for stderr in [
            nix_output!("retry-recovered-single-line"),
            nix_output!("retry-recovered-multi-line"),
        ] {
            assert_eq!(classify(0, stderr), Ok(()), "{stderr}");
        }
    }

    #[test]
    fn a_recovered_download_does_not_explain_a_later_failure() {
        // The builder log also quotes a retry note, which is not Nix's own.
        let stderr = [
            nix_output!("retry-recovered-multi-line"),
            nix_output!("builder-failure"),
        ]
        .concat();
        let failure = check(1, &stderr).expect_err("builder failure");
        assert_eq!(failure.kind, NixFailureKind::EvalOrBuildFailure);
        assert!(
            failure.summary.contains("nfu-fixture-builder.drv"),
            "{}",
            failure.summary
        );
        assert_eq!(failure.stderr, stderr);
    }

    #[test]
    fn a_builder_that_mentions_a_retry_does_not_hide_a_dead_cache() {
        let stderr = [
            nix_output!("cache-failed-exit-0"),
            nix_output!("builder-failure-verbose"),
        ]
        .concat();
        assert_eq!(
            classify(1, &stderr),
            Err(NixFailureKind::NetworkInconclusive)
        );
    }

    #[test]
    fn real_machine_failures_are_not_about_the_package() {
        for stderr in [
            nix_output!("daemon-unreachable"),
            nix_output!("disk-full"),
            nix_output!("disk-full-writing"),
        ] {
            assert_eq!(
                classify(1, stderr),
                Err(NixFailureKind::Infrastructure),
                "{stderr}"
            );
            // It wins over a network diagnostic.
            let both = [nix_output!("cache-failed-exit-1"), stderr].concat();
            assert_eq!(classify(1, &both), Err(NixFailureKind::Infrastructure));
        }
        // What a builder says about its own disk is about the package.
        for quoted in [
            "       > error: No space left on device\n",
            "editor> error: cannot connect to socket at /tmp/s\n",
        ] {
            let stderr = [nix_output!("builder-failure"), quoted].concat();
            assert_eq!(
                classify(1, &stderr),
                Err(NixFailureKind::EvalOrBuildFailure),
                "{stderr}"
            );
        }
    }

    #[test]
    fn a_command_that_did_not_finish_is_an_infrastructure_failure() {
        use std::os::unix::process::ExitStatusExt;

        let spawn = run_process(Path::new("/"), "/nonexistent/nix", &["eval"], false)
            .expect_err("missing program");
        assert_eq!(spawn.kind, NixFailureKind::Infrastructure);

        // Wait status 9: killed by SIGKILL, with what would be a network error.
        let output = CommandOutput {
            status: std::process::ExitStatus::from_raw(9),
            stdout: Vec::new(),
            stderr: b"error: unable to download 'x'\n".to_vec(),
        };
        let killed = check_command_output(
            || "nix build".to_owned(),
            &output,
            None,
            NetworkCheckMode::AlsoWarnOnSuccess,
        )
        .expect_err("killed command");
        assert_eq!(killed.kind, NixFailureKind::Infrastructure);
        assert!(killed.summary.contains("SIGKILL"), "{}", killed.summary);
        assert!(killed.aborts_resolution());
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

       Did you mean `programs.nfu.fallback.order'?
";
        assert_eq!(
            first_meaningful_line(trace).as_deref(),
            Some("error: The option `programs.nfu.fallback.allowStable' does not exist.")
        );
        assert_eq!(
            first_meaningful_line("error: single-line error\n").as_deref(),
            Some("error: single-line error")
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
    fn finds_the_input_that_kept_real_nix_from_writing_the_lock() {
        for stderr in [
            nix_output!("unlocked-input-2.34"),
            nix_output!("unlocked-input-2.36"),
        ] {
            assert_eq!(
                unlocked_input(stderr),
                Some("git+file:///fixture/b"),
                "{stderr}"
            );
            // Only the warning about the worktree goes away.
            let kept = without_dirty_warning(stderr.as_bytes(), Path::new("/fixture/main"));
            let kept = String::from_utf8(kept).expect("UTF-8");
            assert!(!kept.contains("'/fixture/main' is dirty"), "{kept}");
            assert!(kept.contains("'/fixture/b' is dirty"), "{kept}");
            assert_eq!(kept.lines().count(), stderr.lines().count() - 1);
        }
        assert_eq!(unlocked_input("warning: updating lock file\n"), None);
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

    #[test]
    fn update_settings_stripping_removes_only_access_tokens() {
        let json_a = br#"{"access-tokens":{"value":["github.com=tok1"]},"extra-access-tokens":{"value":[]},"substituters":{"value":["https://cache.nixos.org"]}}"#;
        let json_b = br#"{"access-tokens":{"value":["github.com=tok2"]},"substituters":{"value":["https://cache.nixos.org"]}}"#;
        let json_c = br#"{"access-tokens":{"value":["github.com=tok2"]},"substituters":{"value":["https://other.example"]}}"#;
        assert_eq!(
            strip_access_tokens_from_config_json(json_a),
            strip_access_tokens_from_config_json(json_b)
        );
        assert_ne!(
            strip_access_tokens_from_config_json(json_b),
            strip_access_tokens_from_config_json(json_c)
        );

        let cfg_a = "access-tokens = github.com=tok1\nsubstituters = https://cache.nixos.org";
        let cfg_b = "extra-access-tokens = github.com=tok2\nsubstituters = https://cache.nixos.org";
        let cfg_c = "substituters = https://other.example";
        assert_eq!(
            strip_access_tokens_from_nix_config(cfg_a),
            strip_access_tokens_from_nix_config(cfg_b)
        );
        assert_ne!(
            strip_access_tokens_from_nix_config(cfg_b),
            strip_access_tokens_from_nix_config(cfg_c)
        );
    }
}
