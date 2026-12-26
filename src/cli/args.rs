use anstyle::AnsiColor;
use clap::builder::styling::Styles;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::policy::PackageMode;
use crate::transaction::RollbackMode;

use super::format::{BOLD, CYAN};

#[derive(Debug, Clone, ValueEnum)]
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
        .header(BOLD.fg_color(Some(anstyle::Color::Ansi(AnsiColor::Cyan))))
        .usage(BOLD.fg_color(Some(anstyle::Color::Ansi(AnsiColor::Cyan))))
        .literal(BOLD.fg_color(Some(anstyle::Color::Ansi(AnsiColor::Green))))
        .placeholder(CYAN)
}

#[derive(Debug, Parser)]
#[command(
    name = "nfu",
    version,
    about = "Nix Flake Updater (transactional updates with cache checks & per-package fallbacks)",
    after_help = "The current Git flake takes precedence over $FLAKE. Use -V for version and <command> -v for verbose output where supported.\nUse --json for JSON on stdout on success. Errors go to stderr. Exit codes: 0 success, 1 execution error, 2 usage error.",
    styles = cli_styles()
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub(super) enum Commands {
    /// Scaffold nfu.toml and nfu.lock and print flake.nix integration snippet
    Init {
        /// Search NixOS, Darwin and Home Manager outputs for this name before writing
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Package discovery mode. Explicit starts with an empty [packages].include list
        #[arg(long, value_enum)]
        mode: Option<PackageModeArg>,
        /// Validate current HEAD as initial baseline
        #[arg(long)]
        validate_baseline: bool,
        /// Overwrite existing nfu.toml and nfu.lock
        #[arg(long)]
        force: bool,
        /// Write JSON to stdout on success. Errors go to stderr
        #[arg(long)]
        json: bool,
    },
    /// Preview candidate locks in an isolated worktree. Failures may save diagnostics
    Plan {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Repeat --input for each name. Omit to update all inputs
        #[arg(long = "input", value_name = "NAME")]
        inputs: Vec<String>,
        /// Stream live build/check output and detailed logs
        #[arg(short, long)]
        verbose: bool,
        /// Write JSON to stdout on success. Errors go to stderr. Disables live build output
        #[arg(long)]
        json: bool,
    },
    /// Transactionally update inputs, reevaluate all overrides, validate, and promote
    Update {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Repeat --input for each name. Omit to update all inputs
        #[arg(long = "input", value_name = "NAME")]
        inputs: Vec<String>,
        /// Write lockfiles without committing or advancing the validated ref. Keep the first baseline in memory
        #[arg(long)]
        no_commit: bool,
        /// Stream live build/check output and detailed logs
        #[arg(short, long)]
        verbose: bool,
        /// Write JSON to stdout on success. Errors go to stderr. Disables live build output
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
        /// Write JSON to stdout on success. Errors go to stderr. Disables live build output
        #[arg(long)]
        json: bool,
    },
    /// Show active overrides, lock presence, last validated build and failure diagnostics
    Status {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Show detailed override reasons
        #[arg(short, long)]
        verbose: bool,
        /// Write JSON to stdout on success. Errors go to stderr
        #[arg(long)]
        json: bool,
    },
    /// Revert locks (default --all discards local lock edits), revert one input, or show recovery
    Rollback {
        #[command(flatten)]
        mode: RollbackModeArgs,
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Write reverted lockfiles in the working tree without creating a commit
        #[arg(long, conflicts_with = "to_validated")]
        no_commit: bool,
        /// Write JSON to stdout on success. Errors go to stderr
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
#[group(required = false, multiple = false)]
pub(super) struct RollbackModeArgs {
    /// Revert both locks (default). Discards uncommitted lock edits first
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
    pub(super) fn into_mode(self) -> RollbackMode {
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
