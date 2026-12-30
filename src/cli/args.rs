use std::path::PathBuf;

use anstyle::{AnsiColor, Style};
use clap::builder::styling::Styles;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::policy::PackageMode;
use crate::transaction::RollbackMode;

use super::format::{BOLD, CYAN};

const HEADER: Style = BOLD.fg_color(Some(anstyle::Color::Ansi(AnsiColor::Cyan)));
const LITERAL: Style = BOLD.fg_color(Some(anstyle::Color::Ansi(AnsiColor::Green)));

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum PackageModeArg {
    Auto,
    Explicit,
}

impl From<PackageModeArg> for PackageMode {
    fn from(value: PackageModeArg) -> Self {
        match value {
            PackageModeArg::Auto => Self::Auto,
            PackageModeArg::Explicit => Self::Explicit,
        }
    }
}

fn cli_styles() -> Styles {
    Styles::styled()
        .header(HEADER)
        .usage(HEADER)
        .literal(LITERAL)
        .placeholder(CYAN)
}

fn short_after_help() -> String {
    format!(
        "{HEADER}Environment:{HEADER:#}\n  {LITERAL}FLAKE{LITERAL:#}  Fallback flake directory when outside a Git flake"
    )
}

fn long_after_help() -> String {
    format!(
        "{HEADER}Environment:{HEADER:#}\n  {LITERAL}FLAKE{LITERAL:#}  Fallback flake directory when outside a Git flake (current Git flake takes precedence)"
    )
}

#[derive(Debug, Parser)]
#[command(
    name = "nfu",
    version,
    about = "Transactional Nix flake updater with binary-cache checks and per-package fallbacks",
    after_help = short_after_help(),
    after_long_help = long_after_help(),
    styles = cli_styles()
)]
pub(super) struct Cli {
    /// Show detailed decisions and stream build output
    #[arg(short, long, global = true)]
    pub(super) verbose: bool,
    #[command(subcommand)]
    pub(super) command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub(super) enum Commands {
    /// Initialize nfu.toml and nfu.lock in a flake repository
    #[command(
        long_about = "Scaffold nfu.toml and nfu.lock in the repository root and print flake.nix integration instructions."
    )]
    Init {
        /// Select or name the target
        #[arg(long, value_name = "NAME", value_parser = parse_name)]
        target: Option<String>,
        /// Initialize a standalone target from this flake output attribute
        #[arg(long, value_name = "ATTR", value_parser = parse_name)]
        attr: Option<String>,
        /// Package attribute set for a standalone target
        #[arg(long, value_name = "ATTR", requires = "attr", value_parser = parse_name)]
        pkgs_attr: Option<String>,
        /// Package discovery mode (explicit starts with an empty include list)
        #[arg(long, value_enum)]
        mode: Option<PackageModeArg>,
        /// Validate the current configuration as the initial history baseline
        #[arg(long)]
        validate_baseline: bool,
        /// Overwrite existing nfu.toml and nfu.lock
        #[arg(long)]
        force: bool,
        /// Emit machine-readable JSON on stdout
        #[arg(long)]
        json: bool,
    },
    /// Prepare flake and override locks for review
    #[command(
        long_about = "Resolve flake inputs and per-package fallbacks in an isolated worktree with tracked and staged edits. Writes the candidate locks for review. Use nfu build to realize and validate the current pair."
    )]
    Update {
        /// Recheck only this target from nfu.toml (default: every target)
        #[arg(long, value_name = "NAME", value_parser = parse_name)]
        target: Option<String>,
        /// Update only the named input (repeatable; omit to update all)
        #[arg(long = "input", value_name = "NAME", value_parser = parse_input)]
        inputs: Vec<String>,
        /// Reevaluate fallbacks without refreshing flake inputs
        #[arg(long, conflicts_with = "inputs")]
        locked: bool,
        /// Save the candidate as a reusable preview and leave the checkout locks untouched
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON on stdout (disables live output)
        #[arg(long)]
        json: bool,
    },
    /// Build and validate the current lock pair
    #[command(
        long_about = "Validate the existing flake and override locks in an isolated worktree with tracked and staged edits. Reports realized store paths and records success in local history."
    )]
    Build {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME", value_parser = parse_name)]
        target: Option<String>,
        /// Link the realized outputs from this path (relative to the checkout root)
        #[arg(long, value_name = "PATH")]
        out_link: Option<PathBuf>,
        /// Emit machine-readable JSON on stdout (disables live output)
        #[arg(long)]
        json: bool,
    },
    /// Show lock-pair validation, overrides, and failure diagnostics
    Status {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME", value_parser = parse_name)]
        target: Option<String>,
        /// Emit machine-readable JSON on stdout
        #[arg(long)]
        json: bool,
    },
    /// Restore lockfiles in the working tree
    #[command(
        long_about = "Restore flake.lock and nfu.lock in the working tree without committing. Discards uncommitted lock edits against HEAD first; when locks are clean, restores the state prior to the last lock-modifying commit."
    )]
    Rollback {
        #[command(flatten)]
        mode: RollbackModeArgs,
        /// Emit machine-readable JSON on stdout
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
#[group(required = false, multiple = false)]
pub(super) struct RollbackModeArgs {
    /// Restore both lockfiles (default; discards uncommitted lock edits first)
    #[arg(long)]
    all: bool,
    /// Restore a single flake input (or 'all')
    #[arg(long, value_name = "NAME", value_parser = parse_input)]
    input: Option<String>,
}

impl Commands {
    /// Whether this run was asked for JSON output.
    pub(super) const fn json(&self) -> bool {
        match self {
            Self::Init { json, .. }
            | Self::Update { json, .. }
            | Self::Build { json, .. }
            | Self::Status { json, .. }
            | Self::Rollback { json, .. } => *json,
        }
    }
}

impl RollbackModeArgs {
    pub(super) fn into_mode(self) -> RollbackMode {
        if let Some(inp) = self.input {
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

fn parse_name(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("name cannot be blank".into());
    }
    Ok(value.to_owned())
}

fn parse_input(value: &str) -> Result<String, String> {
    if value.trim().is_empty() || value.starts_with('-') {
        return Err("invalid input name: expected a non-blank name not starting with '-'".into());
    }
    Ok(value.to_owned())
}
