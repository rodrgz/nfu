mod args;
mod failure;
mod format;
mod progress;

pub use self::failure::ExecutionError;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};

use crate::git::{DiagnosticLog, GitCliAdapter};
use crate::history::JsonlHistoryStore;
use crate::nix::{NixCliAdapter, S3ReleaseArchiveAdapter};
use crate::shared::observer::{RunEvent, RunObserverPort};
use crate::shared::signal::install_signal_handlers;
use crate::transaction::{
    BuildOptions, InitOptions, RollbackOptions, StatusOptions, TransactionDeps, TransactionError,
    UpdateOptions,
};

use self::args::{Cli, Commands, PackageModeArg};
use self::format::{
    format_build_human, format_init_human, format_rollback_human, format_run_human,
    format_status_human, to_pretty_json,
};
use self::progress::{IndicatifObserver, QuietObserver};

type Result<T> = std::result::Result<T, CliError>;

/// Errors returned by [`run`] when parsing arguments, serializing JSON, or executing a command.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CliError {
    /// Command-line arguments failed validation or could not be parsed.
    #[error(transparent)]
    Arguments(#[from] clap::Error),
    /// Serializing a command report as JSON failed.
    #[error("failed to serialize JSON output: {0}")]
    Json(#[from] serde_json::Error),
    /// Discovering the repository or executing the requested command failed.
    #[error(transparent)]
    Execution(ExecutionError),
}

const fn assert_send_sync<T: Send + Sync>() {}
const _: () = assert_send_sync::<CliError>();

impl CliError {
    /// The status that the process exits with.
    ///
    /// Usage errors exit 2, a run that could not decide anything exits 3, a run
    /// without an acceptable source for some package exits 4, and an
    /// interrupted run exits 128 plus the signal. Other failures exit 1.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Arguments(_) => 2,
            Self::Json(_) => 1,
            Self::Execution(error) => error.exit_code(),
        }
    }

    /// What to print on stdout: the JSON error object of a command that failed
    /// with `--json`.
    #[must_use]
    pub fn json_report(&self) -> Option<&str> {
        match self {
            Self::Arguments(_) | Self::Json(_) => None,
            Self::Execution(error) => error.json_report(),
        }
    }
}

/// Parses CLI arguments and executes the requested `nfu` subcommand.
///
/// Returns the rendered human-readable output or pretty-printed JSON payload on success,
/// including rendered help or version text when `--help` or `--version` is requested.
///
/// # Errors
///
/// Returns [`CliError::Arguments`] when CLI flags or subcommands are invalid,
/// [`CliError::Execution`] when repository discovery or command execution fails, and
/// [`CliError::Json`] if JSON report serialization fails.
///
/// # Examples
///
/// ```
/// let output = nfu::cli::run(["--version"])?;
/// assert!(output.contains("nfu "));
/// # Ok::<(), nfu::cli::CliError>(())
/// ```
pub fn run<I, S>(args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    install_signal_handlers();

    let command_args = std::iter::once("nfu".to_owned())
        .chain(args.into_iter().map(|arg| arg.as_ref().to_owned()));
    let cli = match Cli::try_parse_from(command_args) {
        Ok(parsed) => parsed,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            return Ok(err.render().ansi().to_string());
        }
        Err(err) => return Err(err.into()),
    };

    let Some(command) = cli.command else {
        return Ok(Cli::command().render_help().ansi().to_string());
    };
    if matches!(
        &command,
        Commands::Init {
            attr: Some(_),
            mode: Some(PackageModeArg::Auto),
            ..
        }
    ) {
        return Err(Cli::command()
            .error(
                ErrorKind::ArgumentConflict,
                "--attr requires explicit package mode",
            )
            .into());
    }

    let json = command.json();
    let repo = GitCliAdapter::discover().map_err(|error| failed(error.into(), json))?;
    let nix = NixCliAdapter::new();
    let releases = S3ReleaseArchiveAdapter::with_cache_dir(repo.git_common_dir().join("nfu"));
    let mut history = JsonlHistoryStore::new(repo.git_common_dir());
    let diagnostics = DiagnosticLog::new(repo.git_common_dir());
    let quiet = QuietObserver;
    let progress;
    let observer: &dyn RunObserverPort = match &command {
        Commands::Update { json: false, .. }
        | Commands::Build { json: false, .. }
        | Commands::Init {
            validate_baseline: true,
            json: false,
            ..
        } => {
            progress = IndicatifObserver::new(cli.verbose);
            &progress
        }
        _ => &quiet,
    };
    let mut deps = TransactionDeps {
        repo: &repo,
        nix: &nix,
        releases: &releases,
        history: &mut history,
        observer,
        diagnostics: &diagnostics,
    };

    let output = dispatch_command(&mut deps, command, cli.verbose);
    // On stderr even with `--json`, whether or not the command succeeded.
    if let Some(warning) = history.warning() {
        observer.emit(RunEvent::Clear);
        anstream::eprintln!("warning: {warning}");
    }
    output
}

fn failed(error: TransactionError, json: bool) -> CliError {
    CliError::Execution(ExecutionError::new(error, json))
}

fn dispatch_command(
    deps: &mut TransactionDeps<'_, GitCliAdapter>,
    command: Commands,
    verbose: bool,
) -> Result<String> {
    match command {
        Commands::Init {
            target,
            attr,
            pkgs_attr,
            mode,
            validate_baseline,
            force,
            json,
        } => {
            let opts = InitOptions {
                target,
                attr,
                pkgs_attr,
                mode: mode.map(Into::into),
                validate_baseline,
                force,
                verbose: verbose && !json,
            };
            let report = deps.init(&opts).map_err(|error| failed(error, json))?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_init_human(&report))
            }
        }
        Commands::Update {
            target,
            inputs,
            locked,
            dry_run,
            json,
        } => {
            let opts = UpdateOptions {
                target,
                inputs,
                locked,
                dry_run,
                verbose: verbose && !json,
            };
            let report = deps.update(&opts).map_err(|error| failed(error, json))?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report, verbose))
            }
        }
        Commands::Build {
            target,
            out_link,
            json,
        } => {
            let opts = BuildOptions {
                target,
                out_link,
                verbose: verbose && !json,
            };
            let report = deps.build(&opts).map_err(|error| failed(error, json))?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_build_human(&report))
            }
        }
        Commands::Status { target, json } => {
            let opts = StatusOptions { target };
            let report = deps.status(&opts).map_err(|error| failed(error, json))?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_status_human(&report, verbose))
            }
        }
        Commands::Rollback { mode, json } => {
            let opts = RollbackOptions {
                mode: mode.into_mode(),
            };
            let report = deps.rollback(&opts).map_err(|error| failed(error, json))?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_rollback_human(&report))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transaction::RollbackMode;

    #[test]
    fn clap_rejects_removed_and_conflicting_flags() {
        for argv in [
            vec!["nfu", "rollback", "--all", "--input", "nixpkgs"],
            vec!["nfu", "rollback", "--to-validated"],
            vec!["nfu", "rollback", "--no-commit"],
            vec!["nfu", "update", "--no-commit"],
            vec!["nfu", "retry", "--no-commit"],
        ] {
            assert!(Cli::try_parse_from(argv).is_err());
        }
    }

    #[test]
    fn clap_parses_rollback_input_all_as_all_mode() {
        let cli = Cli::try_parse_from(["nfu", "rollback", "--input", "all"]).unwrap();
        match cli.command {
            Some(Commands::Rollback { mode, .. }) => {
                assert_eq!(mode.into_mode(), RollbackMode::All);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn clap_help_and_version_render_cleanly() {
        let ver = run(["--version"]).unwrap();
        assert!(ver.contains(concat!("nfu ", env!("CARGO_PKG_VERSION"))));
        let short_help = run(std::iter::empty::<&str>()).unwrap();
        assert!(short_help.contains("Environment:"));
        assert!(short_help.contains("FLAKE"));
        assert!(!short_help.contains("Exit codes:"));
        let long_help = run(["--help"]).unwrap();
        let plain_long = anstream::adapter::strip_str(&long_help).to_string();
        assert!(plain_long.contains("rollback"));
        assert!(plain_long.contains("build"));
        assert!(plain_long.contains("Environment:"));
        assert!(plain_long.contains("-v, --verbose"));
        assert!(!plain_long.contains("Exit codes:"));
    }
}
