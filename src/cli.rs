use std::collections::BTreeMap;

use serde::Serialize;

use crate::config::PackageMode;
use crate::engine::{
    self, InitOptions, InitReport, PlanOptions, RetryOptions, RollbackMode, RollbackOptions,
    RollbackReport, RunReport, StatusOptions, StatusReport, UpdateOptions,
};
use crate::error::{NfuError, Result};
use crate::gitops::{install_signal_handlers, RepoContext};
use crate::lockfile::OverrideEntry;

#[derive(Debug)]
enum ParsedCommand {
    Help,
    Version,
    Init { opts: InitOptions, json: bool },
    Plan { opts: PlanOptions, json: bool },
    Update { opts: UpdateOptions, json: bool },
    Retry { opts: RetryOptions, json: bool },
    Status { opts: StatusOptions, verbose: bool, json: bool },
    Rollback { opts: RollbackOptions, json: bool },
}

pub fn run(args: &[String]) -> Result<String> {
    install_signal_handlers();
    let cmd = parse_args(args)?;
    match cmd {
        ParsedCommand::Help => Ok(usage_text()),
        ParsedCommand::Version => Ok(format!("nfu {}", env!("CARGO_PKG_VERSION"))),
        ParsedCommand::Init { opts, json } => {
            let repo = RepoContext::discover()?;
            let report = engine::run_init(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_init_human(&report))
            }
        }
        ParsedCommand::Plan { opts, json } => {
            let repo = RepoContext::discover()?;
            let report = engine::run_plan(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report))
            }
        }
        ParsedCommand::Update { opts, json } => {
            let repo = RepoContext::discover()?;
            let report = engine::run_update(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report))
            }
        }
        ParsedCommand::Retry { opts, json } => {
            let repo = RepoContext::discover()?;
            let report = engine::run_retry(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report))
            }
        }
        ParsedCommand::Status {
            opts,
            verbose,
            json,
        } => {
            let repo = RepoContext::discover()?;
            let report = engine::run_status(&repo, &opts)?;
            if json {
                format_status_json(&report)
            } else {
                Ok(format_status_human(&report, verbose))
            }
        }
        ParsedCommand::Rollback { opts, json } => {
            let repo = RepoContext::discover()?;
            let report = engine::run_rollback(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_rollback_human(&report))
            }
        }
    }
}

fn parse_args(args: &[String]) -> Result<ParsedCommand> {
    if args.is_empty() {
        return Ok(ParsedCommand::Help);
    }
    match args[0].as_str() {
        "-h" | "--help" | "help" => Ok(ParsedCommand::Help),
        "-V" | "--version" | "version" => Ok(ParsedCommand::Version),
        "init" => parse_init(&args[1..]),
        "plan" => parse_plan(&args[1..]),
        "update" => parse_update(&args[1..]),
        "retry" => parse_retry(&args[1..]),
        "status" => parse_status(&args[1..]),
        "rollback" => parse_rollback(&args[1..]),
        other => Err(NfuError::Cli(format!(
            "unknown command '{}' (expected: init, plan, update, retry, status, rollback; use --help)",
            other
        ))),
    }
}

fn parse_init(args: &[String]) -> Result<ParsedCommand> {
    let mut target = None;
    let mut mode: Option<PackageMode> = None;
    let mut validate_baseline = false;
    let mut force = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParsedCommand::Help),
            "--target" => {
                i += 1;
                target = Some(next_arg(args, i, "--target")?);
            }
            "--mode" => {
                i += 1;
                mode = Some(PackageMode::parse(&next_arg(args, i, "--mode")?)?);
            }
            "--validate-baseline" => validate_baseline = true,
            "--force" => force = true,
            "--json" => json = true,
            other => return Err(NfuError::Cli(format!("unknown option for init: {}", other))),
        }
        i += 1;
    }
    Ok(ParsedCommand::Init {
        opts: InitOptions {
            target,
            mode,
            validate_baseline,
            force,
        },
        json,
    })
}

fn parse_plan(args: &[String]) -> Result<ParsedCommand> {
    let mut target = None;
    let mut inputs = Vec::new();
    let mut verbose = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParsedCommand::Help),
            "--target" => {
                i += 1;
                target = Some(next_arg(args, i, "--target")?);
            }
            "--input" => {
                i += 1;
                inputs.push(next_arg(args, i, "--input")?);
            }
            "-v" | "--verbose" => verbose = true,
            "--json" => json = true,
            other => return Err(NfuError::Cli(format!("unknown option for plan: {}", other))),
        }
        i += 1;
    }
    Ok(ParsedCommand::Plan {
        opts: PlanOptions {
            target,
            inputs,
            verbose: verbose && !json,
            quiet: json,
        },
        json,
    })
}

fn parse_update(args: &[String]) -> Result<ParsedCommand> {
    let mut target = None;
    let mut inputs = Vec::new();
    let mut no_commit = false;
    let mut verbose = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParsedCommand::Help),
            "--target" => {
                i += 1;
                target = Some(next_arg(args, i, "--target")?);
            }
            "--input" => {
                i += 1;
                inputs.push(next_arg(args, i, "--input")?);
            }
            "--no-commit" => no_commit = true,
            "-v" | "--verbose" => verbose = true,
            "--json" => json = true,
            other => return Err(NfuError::Cli(format!("unknown option for update: {}", other))),
        }
        i += 1;
    }
    Ok(ParsedCommand::Update {
        opts: UpdateOptions {
            target,
            inputs,
            no_commit,
            verbose: verbose && !json,
            quiet: json,
        },
        json,
    })
}

fn parse_retry(args: &[String]) -> Result<ParsedCommand> {
    let mut target = None;
    let mut no_commit = false;
    let mut verbose = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParsedCommand::Help),
            "--target" => {
                i += 1;
                target = Some(next_arg(args, i, "--target")?);
            }
            "--no-commit" => no_commit = true,
            "-v" | "--verbose" => verbose = true,
            "--json" => json = true,
            other => return Err(NfuError::Cli(format!("unknown option for retry: {}", other))),
        }
        i += 1;
    }
    Ok(ParsedCommand::Retry {
        opts: RetryOptions {
            target,
            no_commit,
            verbose: verbose && !json,
            quiet: json,
        },
        json,
    })
}

fn parse_status(args: &[String]) -> Result<ParsedCommand> {
    let mut target = None;
    let mut verbose = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParsedCommand::Help),
            "--target" => {
                i += 1;
                target = Some(next_arg(args, i, "--target")?);
            }
            "-v" | "--verbose" => verbose = true,
            "--json" => json = true,
            other => return Err(NfuError::Cli(format!("unknown option for status: {}", other))),
        }
        i += 1;
    }
    Ok(ParsedCommand::Status {
        opts: StatusOptions { target },
        verbose,
        json,
    })
}

fn parse_rollback(args: &[String]) -> Result<ParsedCommand> {
    let mut mode = RollbackMode::All;
    let mut mode_explicit = false;
    let mut target = None;
    let mut no_commit = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParsedCommand::Help),
            "--all" => {
                if mode_explicit {
                    return Err(NfuError::Cli(
                        "choose only one rollback mode (--all, --input, or --to-validated)"
                            .to_string(),
                    ));
                }
                mode = RollbackMode::All;
                mode_explicit = true;
            }
            "--input" => {
                if mode_explicit {
                    return Err(NfuError::Cli(
                        "choose only one rollback mode (--all, --input, or --to-validated)"
                            .to_string(),
                    ));
                }
                i += 1;
                let inp = next_arg(args, i, "--input")?;
                mode = if inp == "all" {
                    RollbackMode::All
                } else {
                    RollbackMode::Input(inp)
                };
                mode_explicit = true;
            }
            "--to-validated" => {
                if mode_explicit {
                    return Err(NfuError::Cli(
                        "choose only one rollback mode (--all, --input, or --to-validated)"
                            .to_string(),
                    ));
                }
                mode = RollbackMode::ToValidated;
                mode_explicit = true;
            }
            "--target" => {
                i += 1;
                target = Some(next_arg(args, i, "--target")?);
            }
            "--no-commit" => no_commit = true,
            "--json" => json = true,
            other => return Err(NfuError::Cli(format!("unknown option for rollback: {}", other))),
        }
        i += 1;
    }
    Ok(ParsedCommand::Rollback {
        opts: RollbackOptions {
            mode,
            target,
            no_commit,
        },
        json,
    })
}

fn next_arg(args: &[String], idx: usize, flag: &str) -> Result<String> {
    args.get(idx)
        .filter(|s| !s.starts_with("--"))
        .cloned()
        .ok_or_else(|| NfuError::Cli(format!("{} requires a value", flag)))
}

fn usage_text() -> String {
    r#"nfu - Nix Flake Updater (transactional updates with cache checks & per-package fallbacks)

Usage:
  nfu init [--target <name>] [--mode explicit|auto] [--validate-baseline] [--force] [--json]
  nfu plan [--target <name>] [--input <name>...] [-v|--verbose] [--json]
  nfu update [--target <name>] [--input <name>...] [--no-commit] [-v|--verbose] [--json]
  nfu retry [--target <name>] [--no-commit] [-v|--verbose] [--json]
  nfu status [--target <name>] [-v|--verbose] [--json]
  nfu rollback [--all | --input <name> | --to-validated] [--target <name>] [--no-commit] [--json]

Commands:
  init       Scaffold nfu.toml and nfu.lock and print flake.nix integration snippet
  plan       Evaluate candidate lock and package fallbacks in an isolated worktree (read-only)
  update     Transactionally update inputs, reevaluate all overrides, validate, and promote
  retry      Validate and reevaluate the existing flake.lock without fetching new revisions
  status     Display active overrides, last validated build, and failure diagnostics
  rollback   Revert flake.lock + nfu.lock together, revert one input, or show validated recovery

Options:
  -v, --verbose   Stream live build/check output and detailed logs
  -h, --help      Show this help message
  -V, --version   Show version
"#
    .to_string()
}

fn format_status_human(r: &StatusReport, verbose: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!("Target: {}\n", r.target));
    let last_build = match (&r.last_successful_build, &r.validated_commit) {
        (Some(ts), Some(sha)) => {
            let date = ts.split('T').next().unwrap_or(ts);
            format!("{} ({})", date, &sha[..sha.len().min(8)])
        }
        (None, Some(sha)) => format!("commit {}", &sha[..sha.len().min(8)]),
        _ => "none recorded".to_string(),
    };
    out.push_str(&format!("Last successful build: {}\n", last_build));

    if r.active_overrides.is_empty() {
        out.push_str("\n0 active overrides\n");
    } else {
        out.push('\n');
        let pkg_w = r
            .active_overrides
            .keys()
            .map(|k| k.len())
            .max()
            .unwrap_or(7)
            .max(7)
            + 4;
        let src_w = r
            .active_overrides
            .values()
            .map(|v| v.source.short_label().len())
            .max()
            .unwrap_or(6)
            .max(6)
            + 4;
        out.push_str(&format!(
            "{:<pkg_w$}{:<src_w$}{}\n",
            "Package",
            "Source",
            "Reason",
            pkg_w = pkg_w,
            src_w = src_w
        ));
        let rule_len = pkg_w + src_w + 16;
        out.push_str(&"─".repeat(rule_len));
        out.push('\n');
        for (pkg, ov) in &r.active_overrides {
            out.push_str(&format!(
                "{:<pkg_w$}{:<src_w$}{}\n",
                pkg,
                ov.source.short_label(),
                ov.reason.display_label(),
                pkg_w = pkg_w,
                src_w = src_w
            ));
            if verbose && !ov.detail.is_empty() {
                out.push_str(&format!("  detail: {}\n", ov.detail));
            }
        }
        let n = r.active_overrides.len();
        out.push_str(&format!(
            "\n{} active {}\n",
            n,
            if n == 1 { "override" } else { "overrides" }
        ));
    }

    if let Some(log) = &r.last_failure_log {
        out.push_str(&format!("Last failure diagnostic: {}\n", log));
    }
    out
}

fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    let mut out = serde_json::to_string_pretty(value)?;
    out.push('\n');
    Ok(out)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusJson<'a> {
    target: &'a str,
    validated_commit: Option<&'a str>,
    last_successful_build: Option<&'a str>,
    overrides: &'a BTreeMap<String, OverrideEntry>,
    active_count: usize,
    last_failure_log: Option<&'a str>,
}

fn format_status_json(r: &StatusReport) -> Result<String> {
    to_pretty_json(&StatusJson {
        target: &r.target,
        validated_commit: r.validated_commit.as_deref(),
        last_successful_build: r.last_successful_build.as_deref(),
        overrides: &r.active_overrides,
        active_count: r.active_overrides.len(),
        last_failure_log: r.last_failure_log.as_deref(),
    })
}

fn format_run_human(r: &RunReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("Action: {} (target: {})\n", r.action, r.target));

    if r.input_diffs.is_empty() {
        out.push_str("Inputs: unchanged\n");
    } else {
        out.push_str("Inputs:\n");
        for d in &r.input_diffs {
            out.push_str(&format!("  {}  {} -> {}\n", d.name, d.old_rev, d.new_rev));
        }
    }

    if r.transitions.is_empty() {
        out.push_str("Overrides: none active (all managed packages use primary)\n");
    } else {
        out.push_str("Overrides:\n");
        for t in &r.transitions {
            out.push_str(&format!(
                "  [{}] {} ({} -> {}): {}\n",
                t.kind.as_str(),
                t.package,
                t.from,
                t.to,
                t.reason
            ));
        }
    }

    if let Some(sha) = &r.committed_sha {
        out.push_str(&format!(
            "Committed: {} (validated ref updated: {})\n",
            &sha[..sha.len().min(8)],
            r.validated_ref_updated
        ));
    }
    for note in &r.notes {
        out.push_str(&format!("Note: {}\n", note));
    }
    if r.action != "plan" {
        out.push_str("System activation was NOT run (activate explicitly when ready).\n");
    }
    out
}

fn format_init_human(r: &InitReport) -> String {
    let mut out = String::new();
    out.push_str("Initialized nfu configuration:\n");
    out.push_str(&format!(
        "  nfu.toml: {} (target: {} [{} -> {}])\n",
        if r.created_toml { "created" } else { "kept" },
        r.detected_target,
        r.detected_type.as_str(),
        r.detected_attr
    ));
    out.push_str(&format!(
        "  nfu.lock: {}\n",
        if r.created_lock { "created" } else { "kept" }
    ));
    if let Some(sha) = &r.baseline_validated_sha {
        out.push_str(&format!("  baseline validated: {}\n", sha));
    }
    out.push('\n');
    out.push_str(&r.snippet);
    out.push('\n');
    out
}

fn format_rollback_human(r: &RollbackReport) -> String {
    let mut out = format!("{}\n", r.message);
    for cmd in &r.recovery_commands {
        out.push_str(&format!("  {}\n", cmd));
    }
    out
}
