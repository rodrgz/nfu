use std::path::Path;
use std::process::ExitStatus;

use crate::resolution::{NixFailure, NixFailureKind};
use crate::shared::process::{self, ProcessError};

/// Captured result of a Nix child process. The shared process port owns the
/// signal-aware waiting and TTY/tee selection; this wrapper converts bytes to
/// the text representation used by Nix diagnostics.
#[derive(Debug)]
pub(crate) struct CommandOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) fn run_command_streaming_or_captured(
    cwd: &Path,
    bin: &str,
    args: &[String],
    stream_output: bool,
) -> Result<CommandOutput, NixFailure> {
    process::run_command(cwd, bin, args, stream_output)
        .map(|output| CommandOutput {
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
        .map_err(|error| process_error_to_failure(bin, args, error))
}

fn process_error_to_failure(bin: &str, args: &[String], error: ProcessError) -> NixFailure {
    let command = if args.is_empty() {
        bin.to_string()
    } else {
        format!("{} {}", bin, args.join(" "))
    };
    let (kind, summary) = match error {
        ProcessError::Interrupted { .. } => (
            NixFailureKind::Interrupted,
            "execution interrupted".to_string(),
        ),
        other => (NixFailureKind::EvalOrBuildFailure, other.to_string()),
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
