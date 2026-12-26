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
        "{HEADER}Environment:{HEADER:#}\n  {LITERAL}FLAKE{LITERAL:#}  Fallback flake directory when outside a Git flake (current Git flake takes precedence)\n\n{HEADER}Exit codes:{HEADER:#}\n  {LITERAL}0{LITERAL:#}  Success\n  {LITERAL}1{LITERAL:#}  Execution error\n  {LITERAL}2{LITERAL:#}  Usage error"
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
        /// Select target from NixOS, Darwin, or Home Manager outputs
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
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
    /// Preview candidate input updates and package fallbacks
    #[command(
        long_about = "Update flake inputs and resolve package fallbacks in an isolated worktree without modifying lockfiles. Failures may save diagnostics to .git/nfu/last-failure.log."
    )]
    Plan {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Update only the named input (repeatable; omit to update all)
        #[arg(long = "input", value_name = "NAME")]
        inputs: Vec<String>,
        /// Stream build output and detailed resolution logs
        #[arg(short, long)]
        verbose: bool,
        /// Emit machine-readable JSON on stdout (disables live output)
        #[arg(long)]
        json: bool,
    },
    /// Update flake inputs, validate, and write lockfiles
    #[command(
        long_about = "Update flake inputs in an isolated worktree (mirroring tracked and staged edits), resolve per-package fallbacks, validate the target, and write flake.lock and nfu.lock in the working tree without committing."
    )]
    Update {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Update only the named input (repeatable; omit to update all)
        #[arg(long = "input", value_name = "NAME")]
        inputs: Vec<String>,
        /// Stream build output and detailed resolution logs
        #[arg(short, long)]
        verbose: bool,
        /// Emit machine-readable JSON on stdout (disables live output)
        #[arg(long)]
        json: bool,
    },
    /// Revalidate the current flake.lock without updating inputs
    #[command(
        long_about = "Reevaluate overrides and validate the current flake.lock with local tracked and staged edits, writing updated lockfiles in the working tree without committing."
    )]
    Retry {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Stream build output and detailed resolution logs
        #[arg(short, long)]
        verbose: bool,
        /// Emit machine-readable JSON on stdout (disables live output)
        #[arg(long)]
        json: bool,
    },
    /// Show active overrides, last build, and failure diagnostics
    Status {
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Show detailed override reasons
        #[arg(short, long)]
        verbose: bool,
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
        /// Target name from nfu.toml
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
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
    #[arg(long, value_name = "NAME")]
    input: Option<String>,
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
