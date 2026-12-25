use std::collections::BTreeMap;

use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand};
use serde::Serialize;

use crate::config::PackageMode;
use crate::engine::{
    self, InitOptions, InitReport, PlanOptions, RetryOptions, RollbackMode, RollbackOptions,
    RollbackReport, RunReport, StatusOptions, StatusReport, UpdateOptions,
};
use crate::error::Result;
use crate::gitops::{install_signal_handlers, RepoContext};
use crate::lockfile::OverrideEntry;

#[derive(Debug, Parser)]
#[command(
    name = "nfu",
    version,
    about = "Nix Flake Updater (transactional updates with cache checks & per-package fallbacks)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Scaffold nfu.toml and nfu.lock and print flake.nix integration snippet
    Init {
        /// Target name to initialize
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Package discovery mode
        #[arg(long, value_enum)]
        mode: Option<PackageMode>,
        /// Validate current HEAD as initial baseline
        #[arg(long)]
        validate_baseline: bool,
        /// Overwrite existing nfu.toml and nfu.lock
        #[arg(long)]
        force: bool,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Evaluate candidate lock and package fallbacks in an isolated worktree (read-only)
    Plan {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Limit update to specific flake input(s)
        #[arg(long = "input", value_name = "NAME")]
        inputs: Vec<String>,
        /// Stream live build/check output and detailed logs
        #[arg(short, long)]
        verbose: bool,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Transactionally update inputs, reevaluate all overrides, validate, and promote
    Update {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Limit update to specific flake input(s)
        #[arg(long = "input", value_name = "NAME")]
        inputs: Vec<String>,
        /// Update lockfiles in the working tree without committing or advancing validated ref
        #[arg(long)]
        no_commit: bool,
        /// Stream live build/check output and detailed logs
        #[arg(short, long)]
        verbose: bool,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Validate and reevaluate the existing flake.lock without fetching new revisions
    Retry {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Write lockfiles without committing or advancing validated ref
        #[arg(long)]
        no_commit: bool,
        /// Stream live build/check output and detailed logs
        #[arg(short, long)]
        verbose: bool,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Display active overrides, last validated build, and failure diagnostics
    Status {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Show detailed override reasons
        #[arg(short, long)]
        verbose: bool,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Revert flake.lock + nfu.lock together, revert one input, or show validated recovery
    Rollback {
        #[command(flatten)]
        mode: RollbackModeArgs,
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Revert lockfiles in the working tree without creating a commit
        #[arg(long)]
        no_commit: bool,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
#[group(required = false, multiple = false)]
struct RollbackModeArgs {
    /// Revert flake.lock and nfu.lock together
    #[arg(long)]
    all: bool,
    /// Revert a single flake input (or 'all')
    #[arg(long, value_name = "NAME")]
    input: Option<String>,
    /// Print safe recovery commands for the last validated commit
    #[arg(long)]
    to_validated: bool,
}

impl RollbackModeArgs {
    fn into_mode(self) -> RollbackMode {
        if self.to_validated {
            RollbackMode::ToValidated
        } else if let Some(inp) = self.input {
            if inp == "all" {
                RollbackMode::All
            } else {
                RollbackMode::Input(inp)
            }
        } else {
            RollbackMode::All
        }
    }
}

pub fn run(args: &[String]) -> Result<String> {
    install_signal_handlers();

    let argv = std::iter::once("nfu").chain(args.iter().map(String::as_str));
    let cli = match Cli::try_parse_from(argv) {
        Ok(parsed) => parsed,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            return Ok(err.render().to_string());
        }
        Err(err) => return Err(err.into()),
    };

    let Some(command) = cli.command else {
        return Ok(Cli::command().render_help().to_string());
    };

    match command {
        Commands::Init {
            target,
            mode,
            validate_baseline,
            force,
            json,
        } => {
            let repo = RepoContext::discover()?;
            let opts = InitOptions {
                target,
                mode,
                validate_baseline,
                force,
            };
            let report = engine::run_init(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_init_human(&report))
            }
        }
        Commands::Plan {
            target,
            inputs,
            verbose,
            json,
        } => {
            let repo = RepoContext::discover()?;
            let opts = PlanOptions {
                target,
                inputs,
                verbose: verbose && !json,
                quiet: json,
            };
            let report = engine::run_plan(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report))
            }
        }
        Commands::Update {
            target,
            inputs,
            no_commit,
            verbose,
            json,
        } => {
            let repo = RepoContext::discover()?;
            let opts = UpdateOptions {
                target,
                inputs,
                no_commit,
                verbose: verbose && !json,
                quiet: json,
            };
            let report = engine::run_update(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report))
            }
        }
        Commands::Retry {
            target,
            no_commit,
            verbose,
            json,
        } => {
            let repo = RepoContext::discover()?;
            let opts = RetryOptions {
                target,
                no_commit,
                verbose: verbose && !json,
                quiet: json,
            };
            let report = engine::run_retry(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report))
            }
        }
        Commands::Status {
            target,
            verbose,
            json,
        } => {
            let repo = RepoContext::discover()?;
            let opts = StatusOptions { target };
            let report = engine::run_status(&repo, &opts)?;
            if json {
                format_status_json(&report)
            } else {
                Ok(format_status_human(&report, verbose))
            }
        }
        Commands::Rollback {
            mode,
            target,
            no_commit,
            json,
        } => {
            let repo = RepoContext::discover()?;
            let opts = RollbackOptions {
                mode: mode.into_mode(),
                target,
                no_commit,
            };
            let report = engine::run_rollback(&repo, &opts)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_rollback_human(&report))
            }
        }
    }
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
            .map(|k| k.chars().count())
            .max()
            .unwrap_or(7)
            .max(7)
            + 4;
        let src_w = r
            .active_overrides
            .values()
            .map(|v| v.source.short_label().chars().count())
            .max()
            .unwrap_or(6)
            .max(6)
            + 4;
        out.push_str(&format!(
            "{:<pkg_w$}{:<src_w$}Reason\n",
            "Package",
            "Source",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clap_rejects_conflicting_rollback_modes() {
        let res = Cli::try_parse_from(["nfu", "rollback", "--all", "--to-validated"]);
        assert!(res.is_err());
    }

    #[test]
    fn clap_parses_rollback_input_all_as_all_mode() {
        let cli = Cli::try_parse_from(["nfu", "rollback", "--input", "all"]).unwrap();
        match cli.command {
            Some(Commands::Rollback { mode, .. }) => assert_eq!(mode.into_mode(), RollbackMode::All),
            other => panic!("unexpected command: {:?}", other),
        }
    }

    #[test]
    fn clap_help_and_version_render_cleanly() {
        let ver = run(&["--version".to_string()]).unwrap();
        assert!(ver.contains("nfu 0.1.0"));
        let help = run(&["--help".to_string()]).unwrap();
        assert!(help.contains("rollback"));
    }
}
