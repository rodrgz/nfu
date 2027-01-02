//! How a failed command is reported: the exit status, the text for stderr and,
//! with `--json`, the object for stdout.

use std::borrow::Cow;
use std::error::Error;
use std::fmt;

use serde::Serialize;

use crate::shared::failure::FailureKind;
use crate::shared::signal;
use crate::transaction::TransactionError;

use super::format::to_pretty_json;

/// A command that started and did not succeed.
#[derive(Debug)]
pub struct ExecutionError {
    error: Box<dyn Error + Send + Sync>,
    exit_code: u8,
    json_report: Option<String>,
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl Error for ExecutionError {
    /// The cause of the error that this one shows, so that no message repeats.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.error.source()
    }
}

#[derive(Serialize)]
struct Report<'a> {
    error: Failure<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Failure<'a> {
    kind: FailureKind,
    message: String,
    log_path: Option<Cow<'a, str>>,
}

impl ExecutionError {
    pub(super) fn new(error: TransactionError, json: bool) -> Self {
        // Whatever a signal cut short, the run stopped because of the signal.
        let signal = signal::stop_signal();
        let kind = signal.map_or_else(|| error.kind(), |_| FailureKind::Interrupted);
        let report = Report {
            error: Failure {
                kind,
                message: error.message(),
                log_path: error.log_path().map(|path| path.to_string_lossy()),
            },
        };
        // Strings and an enum always serialize.
        let json_report = json.then(|| to_pretty_json(&report).ok()).flatten();
        Self {
            exit_code: exit_code(kind, signal),
            json_report,
            error: Box::new(error),
        }
    }

    pub(super) const fn exit_code(&self) -> u8 {
        self.exit_code
    }

    pub(super) fn json_report(&self) -> Option<&str> {
        self.json_report.as_deref()
    }
}

fn exit_code(kind: FailureKind, signal: Option<i32>) -> u8 {
    match kind {
        FailureKind::Failure => 1,
        FailureKind::Network | FailureKind::Machine => 3,
        FailureKind::NoAcceptableSource => 4,
        // Only a signal interrupts a run.
        FailureKind::Interrupted => signal
            .and_then(|signal| u8::try_from(signal::exit_status(signal)).ok())
            .unwrap_or(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CliError;
    use crate::transaction::workspace::GitError;

    #[test]
    fn the_causes_follow_the_message_without_repeating_it() {
        let cause = GitError::Message("disk on fire".to_owned());
        let error = TransactionError::RestoreFile {
            path: "flake.lock".into(),
            write_error: cause,
            restore_error: Box::new(GitError::Message("still on fire".to_owned())),
        };
        let message = error.to_string();
        let error = CliError::Execution(ExecutionError::new(error, false));
        assert_eq!(error.to_string(), message);
        let source = error.source().expect("a cause");
        assert_eq!(source.to_string(), "disk on fire");
        assert!(source.source().is_none());
    }
}
