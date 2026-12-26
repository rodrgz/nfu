use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use thiserror::Error;

use super::signal;

/// Controls how a subprocess forwards its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Captures stdout and stderr.
    Captured,
    /// Inherits stdout and stderr.
    Inherit,
    /// Captures stdout and stderr while forwarding them live.
    Tee,
}

#[derive(Debug)]
pub struct CommandOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("failed to start '{program}': {source}")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("I/O error while running '{program}': {source}")]
    Io {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("'{program}' was interrupted by a signal")]
    Interrupted { program: String },
    #[error("output reader for '{program}' panicked")]
    ReaderPanicked { program: String },
}

/// Runs a signal-aware command. Streaming inherits the terminal or tees
/// redirected output so it remains available for diagnostics.
pub fn run_command(
    cwd: &Path,
    program: &str,
    args: &[String],
    stream_output: bool,
) -> Result<CommandOutput, ProcessError> {
    let mode = if !stream_output {
        OutputMode::Captured
    } else if io::stderr().is_terminal() {
        OutputMode::Inherit
    } else {
        OutputMode::Tee
    };
    run_command_with_mode(cwd, program, args, mode)
}

/// Runs a command with the specified output mode.
pub fn run_command_with_mode(
    cwd: &Path,
    program: &str,
    args: &[String],
    mode: OutputMode,
) -> Result<CommandOutput, ProcessError> {
    if signal::is_interrupted() {
        return Err(ProcessError::Interrupted {
            program: program.to_owned(),
        });
    }
    let mut command = Command::new(program);
    command.current_dir(cwd).args(args);
    match mode {
        OutputMode::Captured | OutputMode::Tee => {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
        }
        OutputMode::Inherit => {
            command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        }
    }
    let private_process_group = !matches!(mode, OutputMode::Inherit);
    configure_process_group(&mut command, private_process_group);

    let mut child = command.spawn().map_err(|source| ProcessError::Spawn {
        program: program.to_owned(),
        source,
    })?;

    let readers = match mode {
        OutputMode::Captured | OutputMode::Tee => {
            match spawn_readers(&mut child, mode == OutputMode::Tee, program) {
                Ok(readers) => Some(readers),
                Err(error) => {
                    terminate_child(&mut child, private_process_group);
                    let _ = child.wait();
                    return Err(error);
                }
            }
        }
        OutputMode::Inherit => None,
    };

    let status = wait_for_exit(&mut child, program, private_process_group)?;
    let (stdout, stderr) = match readers {
        Some((stdout_reader, stderr_reader)) => {
            // A descendant can hold a pipe open after the direct child exits.
            // `child` was already reaped by `wait_for_exit`, so do not signal
            // its PID/PGID again on interruption.
            while !stdout_reader.is_finished() || !stderr_reader.is_finished() {
                if signal::is_interrupted() {
                    return Err(ProcessError::Interrupted {
                        program: program.to_owned(),
                    });
                }
                thread::sleep(Duration::from_millis(25));
            }
            (
                join_reader(stdout_reader, program)?,
                join_reader(stderr_reader, program)?,
            )
        }
        None => (Vec::new(), Vec::new()),
    };

    Ok(CommandOutput {
        status,
        stdout,
        stderr,
    })
}

type Reader = thread::JoinHandle<Result<Vec<u8>, io::Error>>;

fn spawn_readers(
    child: &mut Child,
    tee: bool,
    program: &str,
) -> Result<(Reader, Reader), ProcessError> {
    let stdout = child.stdout.take().ok_or_else(|| ProcessError::Io {
        program: program.to_owned(),
        source: io::Error::new(io::ErrorKind::BrokenPipe, "stdout was not connected"),
    })?;
    let stderr = child.stderr.take().ok_or_else(|| ProcessError::Io {
        program: program.to_owned(),
        source: io::Error::new(io::ErrorKind::BrokenPipe, "stderr was not connected"),
    })?;

    let stdout_program = program.to_owned();
    let stdout_reader = thread::Builder::new()
        .name(format!("nfu-{program}-stdout"))
        .spawn(move || read_stream(stdout, tee, true))
        .map_err(|source| ProcessError::Io {
            program: stdout_program,
            source,
        })?;
    let stderr_program = program.to_owned();
    let stderr_reader = thread::Builder::new()
        .name(format!("nfu-{program}-stderr"))
        .spawn(move || read_stream(stderr, tee, false))
        .map_err(|source| ProcessError::Io {
            program: stderr_program,
            source,
        })?;
    Ok((stdout_reader, stderr_reader))
}

fn read_stream<R: Read>(mut reader: R, mut tee: bool, stdout: bool) -> Result<Vec<u8>, io::Error> {
    let mut captured = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];

    loop {
        let count = match reader.read(&mut chunk) {
            Ok(count) => count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if count == 0 {
            break;
        }
        captured.extend_from_slice(&chunk[..count]);
        if tee {
            // Continue capturing even if the downstream consumer closes its pipe.
            let forwarded = if stdout {
                let mut output = io::stdout().lock();
                output
                    .write_all(&chunk[..count])
                    .and_then(|()| output.flush())
            } else {
                let mut output = io::stderr().lock();
                output
                    .write_all(&chunk[..count])
                    .and_then(|()| output.flush())
            };
            tee = forwarded.is_ok();
        }
    }
    Ok(captured)
}

fn join_reader(reader: Reader, program: &str) -> Result<Vec<u8>, ProcessError> {
    match reader.join() {
        Ok(result) => result.map_err(|source| ProcessError::Io {
            program: program.to_owned(),
            source,
        }),
        Err(_) => Err(ProcessError::ReaderPanicked {
            program: program.to_owned(),
        }),
    }
}

fn wait_for_exit(
    child: &mut Child,
    program: &str,
    private_process_group: bool,
) -> Result<ExitStatus, ProcessError> {
    loop {
        // Check the sticky flag before observing exit status. A signal racing
        // with a fast child must still unwind as an interruption.
        if signal::is_interrupted() {
            terminate_child(child, private_process_group);
            let _ = child.wait();
            return Err(ProcessError::Interrupted {
                program: program.to_owned(),
            });
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if signal::is_interrupted() {
                    return Err(ProcessError::Interrupted {
                        program: program.to_owned(),
                    });
                }
                return Ok(status);
            }
            Ok(None) => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(source) => {
                terminate_child(child, private_process_group);
                let _ = child.wait();
                return Err(ProcessError::Io {
                    program: program.to_owned(),
                    source,
                });
            }
        }
    }
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command, private_process_group: bool) {
    use std::os::unix::process::CommandExt;

    if private_process_group {
        // A private group lets captured/tee commands clean descendants. An
        // inherited TTY intentionally keeps the foreground group unchanged so
        // interactive tools retain their native terminal behavior.
        command.process_group(0);
    }
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command, _private_process_group: bool) {}

#[cfg(unix)]
fn terminate_child(child: &mut Child, private_process_group: bool) {
    if private_process_group
        && let Ok(pid) = libc::pid_t::try_from(child.id())
        && pid > 1
    {
        // The negative PID targets the private process group. The
        // individual kill below covers a process that left the group.
        unsafe {
            let _ = libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn terminate_child(child: &mut Child, _private_process_group: bool) {
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    fn shell_args(script: &str) -> Vec<String> {
        vec!["-c".to_owned(), script.to_owned()]
    }

    #[test]
    fn captures_stdout_and_stderr_without_blocking() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let output = run_command_with_mode(
            temp.path(),
            "sh",
            &shell_args("printf out; printf err >&2"),
            OutputMode::Captured,
        )
        .expect("command output");

        assert!(output.status.success());
        assert_eq!(output.stdout, b"out");
        assert_eq!(output.stderr, b"err");
    }

    #[test]
    fn tee_captures_streams_separately() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let output = run_command_with_mode(
            temp.path(),
            "sh",
            &shell_args("printf out; printf err >&2"),
            OutputMode::Tee,
        )
        .expect("command output");

        assert!(output.status.success());
        assert_eq!(output.stdout, b"out");
        assert_eq!(output.stderr, b"err");
    }

    #[test]
    fn read_stream_retries_on_eintr() {
        struct InterruptingReader {
            steps: VecDeque<Result<&'static [u8], io::ErrorKind>>,
        }

        impl Read for InterruptingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.steps.pop_front() {
                    Some(Ok(bytes)) => {
                        let len = bytes.len().min(buf.len());
                        buf[..len].copy_from_slice(&bytes[..len]);
                        Ok(len)
                    }
                    Some(Err(kind)) => Err(io::Error::new(kind, "interrupted")),
                    None => Ok(0),
                }
            }
        }

        let reader = InterruptingReader {
            steps: VecDeque::from([
                Err(io::ErrorKind::Interrupted),
                Ok(b"hello ".as_slice()),
                Err(io::ErrorKind::Interrupted),
                Err(io::ErrorKind::Interrupted),
                Ok(b"world".as_slice()),
            ]),
        };

        let captured = read_stream(reader, false, true).expect("captured bytes");
        assert_eq!(captured, b"hello world");
    }

    #[test]
    fn captures_large_concurrent_stdout_and_stderr_without_deadlock() {
        let temp = tempfile::tempdir().expect("temporary directory");
        // Write 140 KiB (> 128 KiB, well above Linux's 64 KiB pipe buffer) to
        // both stdout and stderr interleaved to verify concurrent draining.
        let script = r#"
            o='oooo'; o="$o$o$o$o"; o="$o$o$o$o"; o="$o$o$o$o"; o="$o$o$o$o"
            e='eeee'; e="$e$e$e$e"; e="$e$e$e$e"; e="$e$e$e$e"; e="$e$e$e$e"
            i=0
            while [ "$i" -lt 140 ]; do
                printf '%s' "$o"
                printf '%s' "$e" >&2
                i=$((i + 1))
            done
        "#;
        let output = run_command_with_mode(
            temp.path(),
            "sh",
            &shell_args(script),
            OutputMode::Captured,
        )
        .expect("command output");

        let expected_len = 140 * 1024;
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), expected_len);
        assert_eq!(output.stderr.len(), expected_len);
        assert!(output.stdout.iter().all(|&b| b == b'o'));
        assert!(output.stderr.iter().all(|&b| b == b'e'));
    }
}
