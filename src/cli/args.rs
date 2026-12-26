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
        /// Target name to initialize
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Package discovery mode
        #[arg(long, value_enum)]
        mode: Option<PackageModeArg>,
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
pub(super) struct RollbackModeArgs {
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
