mod args;
mod format;
mod progress;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};

use crate::git::{DiagnosticLog, GitCliAdapter};
use crate::history::JsonlHistoryStore;
use crate::nix::{NixCliAdapter, S3ReleaseArchiveAdapter};
use crate::shared::observer::RunObserverPort;
use crate::shared::signal::install_signal_handlers;
use crate::transaction::{
    InitOptions, PlanOptions, RetryOptions, RollbackOptions, StatusOptions, TransactionDeps,
    UpdateOptions,
};

use self::args::{Cli, Commands};
use self::format::*;
use self::progress::{IndicatifObserver, QuietObserver};

type Result<T> = std::result::Result<T, CliError>;

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error(transparent)]
    Arguments(#[from] clap::Error),
    #[error("JSON parse/serialize error: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Execution(Box<dyn std::error::Error>),
}

impl CliError {
    fn execution(error: impl std::error::Error + 'static) -> Self {
        Self::Execution(Box::new(error))
    }
}

pub fn run(args: &[String]) -> Result<String> {
    install_signal_handlers();

    if args.first().is_some_and(|arg| arg == "-v") {
        return Err(Cli::command()
            .error(
                ErrorKind::UnknownArgument,
                "Use -V for version or nfu <command> -v for verbose output.",
            )
            .into());
    }
    let argv = std::iter::once("nfu").chain(args.iter().map(String::as_str));
    let cli = match Cli::try_parse_from(argv) {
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

    let repo = GitCliAdapter::discover().map_err(CliError::execution)?;
    let nix = NixCliAdapter::new();
    let releases = S3ReleaseArchiveAdapter::new();
    let mut history = JsonlHistoryStore::new(repo.git_common_dir());
    let diagnostics = DiagnosticLog::new(repo.git_common_dir());
    let quiet = QuietObserver;
    let progress;
    let observer: &dyn RunObserverPort = match &command {
        Commands::Plan {
            verbose,
            json: false,
            ..
        }
        | Commands::Update {
            verbose,
            json: false,
            ..
        }
        | Commands::Retry {
            verbose,
            json: false,
            ..
        } => {
            progress = IndicatifObserver::new(*verbose);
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

    match command {
        Commands::Init {
            target,
            mode,
            validate_baseline,
            force,
            json,
        } => {
            let opts = InitOptions {
                target,
                mode: mode.map(Into::into),
                validate_baseline,
                force,
            };
            let report = deps.init(&opts).map_err(CliError::execution)?;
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
            let opts = PlanOptions {
                target,
                inputs,
                verbose: verbose && !json,
            };
            let report = deps.plan(&opts).map_err(CliError::execution)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report))
            }
        }
        Commands::Update {
            target,
            inputs,
            verbose,
            json,
        } => {
            let opts = UpdateOptions {
                target,
                inputs,
                verbose: verbose && !json,
            };
            let report = deps.update(&opts).map_err(CliError::execution)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_run_human(&report))
            }
        }
        Commands::Retry {
            target,
            verbose,
            json,
        } => {
            let opts = RetryOptions {
                target,
                verbose: verbose && !json,
            };
            let report = deps.retry(&opts).map_err(CliError::execution)?;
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
            let opts = StatusOptions { target };
            let report = deps.status(&opts).map_err(CliError::execution)?;
            if json {
                to_pretty_json(&report)
            } else {
                Ok(format_status_human(&report, verbose))
            }
        }
        Commands::Rollback {
            mode,
            target,
            json,
        } => {
            let opts = RollbackOptions {
                mode: mode.into_mode(),
                target,
            };
            let report = deps.rollback(&opts).map_err(CliError::execution)?;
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
                assert_eq!(mode.into_mode(), RollbackMode::All)
            }
            other => panic!("unexpected command: {:?}", other),
        }
    }

    #[test]
    fn clap_help_and_version_render_cleanly() {
        let ver = run(&["--version".to_string()]).unwrap();
        assert!(ver.contains("nfu 0.1.0"));
        let short_help = run(&[]).unwrap();
        assert!(short_help.contains("Environment:"));
        assert!(short_help.contains("FLAKE"));
        assert!(!short_help.contains("Exit codes:"));
        let long_help = run(&["--help".to_string()]).unwrap();
        assert!(long_help.contains("rollback"));
        assert!(long_help.contains("Environment:"));
        assert!(long_help.contains("Exit codes:"));
    }
}
