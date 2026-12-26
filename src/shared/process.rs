use std::ffi::OsStr;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use thiserror::Error;

use super::signal;

/// Controls how a subprocess forwards its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// Captures stdout and stderr.
    Captured,
    /// Inherits stdout and stderr.
    Inherit,
    /// Captures stdout and stderr while forwarding them live.
    Tee,
}

#[derive(Debug)]
pub(crate) struct CommandOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

impl CommandOutput {
    pub(crate) fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub(crate) fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

#[derive(Debug, Error)]
pub(crate) enum ProcessError {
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

fn io_err(program: &str, source: io::Error) -> ProcessError {
    ProcessError::Io {
        program: program.to_owned(),
        source,
    }
}

fn interrupted(program: &str) -> ProcessError {
    ProcessError::Interrupted {
        program: program.to_owned(),
    }
}

/// Runs a signal-aware command. Streaming inherits the terminal or tees
/// redirected output so it remains available for diagnostics.
pub(crate) fn run_command(
    cwd: &Path,
    program: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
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
pub(crate) fn run_command_with_mode(
    cwd: &Path,
    program: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    mode: OutputMode,
) -> Result<CommandOutput, ProcessError> {
    if signal::is_interrupted() {
        return Err(interrupted(program));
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
                    // Best-effort reap after spawn-reader failure; primary error is returned below.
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
            // its PID/PGID again on interruption; intentionally detach the
            // reader threads rather than blocking shutdown indefinitely.
            while !stdout_reader.is_finished() || !stderr_reader.is_finished() {
                if signal::is_interrupted() {
                    return Err(interrupted(program));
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

#[derive(Clone, Copy)]
enum StreamKind {
    Stdout,
    Stderr,
}

impl StreamKind {
    fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }

    fn write_and_flush(self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Stdout => write_and_flush(&mut io::stdout().lock(), bytes),
            Self::Stderr => write_and_flush(&mut io::stderr().lock(), bytes),
        }
    }
}

fn write_and_flush(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    output.write_all(bytes)?;
    output.flush()
}

fn spawn_readers(
    child: &mut Child,
    tee: bool,
    program: &str,
) -> Result<(Reader, Reader), ProcessError> {
    let stdout = spawn_reader(child.stdout.take(), StreamKind::Stdout, tee, program)?;
    let stderr = spawn_reader(child.stderr.take(), StreamKind::Stderr, tee, program)?;
    Ok((stdout, stderr))
}

fn spawn_reader<R: Read + Send + 'static>(
    stream: Option<R>,
    kind: StreamKind,
    tee: bool,
    program: &str,
) -> Result<Reader, ProcessError> {
    let stream_name = kind.name();
    let reader = stream.ok_or_else(|| {
        io_err(
            program,
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("{stream_name} was not connected"),
            ),
        )
    })?;
    thread::Builder::new()
        .name(format!("nfu-{program}-{stream_name}"))
        .spawn(move || read_stream(reader, tee, kind))
        .map_err(|source| io_err(program, source))
}

fn read_stream<R: Read>(
    mut reader: R,
    mut tee: bool,
    kind: StreamKind,
) -> Result<Vec<u8>, io::Error> {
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
        let Some(bytes) = chunk.get(..count) else {
            break;
        };
        captured.extend_from_slice(bytes);
        if tee {
            // Continue capturing even if the downstream consumer closes its pipe.
            tee = kind.write_and_flush(bytes).is_ok();
        }
    }
    Ok(captured)
}

fn join_reader(reader: Reader, program: &str) -> Result<Vec<u8>, ProcessError> {
    match reader.join() {
        Ok(result) => result.map_err(|source| io_err(program, source)),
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
            // Best-effort reap during signal unwind; interruption error takes precedence.
            let _ = child.wait();
            return Err(interrupted(program));
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if signal::is_interrupted() {
                    return Err(interrupted(program));
                }
                return Ok(status);
            }
            Ok(None) => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(source) => {
                terminate_child(child, private_process_group);
                // Best-effort reap after try_wait error; original I/O error is returned.
                let _ = child.wait();
                return Err(io_err(program, source));
            }
        }
    }
}

fn configure_process_group(command: &mut Command, private_process_group: bool) {
    if private_process_group {
        // A private group lets captured/tee commands clean descendants. An
        // inherited TTY intentionally keeps the foreground group unchanged so
        // interactive tools retain their native terminal behavior.
        command.process_group(0);
    }
}

fn terminate_child(child: &mut Child, private_process_group: bool) {
    if private_process_group
        && let Ok(pid) = libc::pid_t::try_from(child.id())
        && pid > 1
    {
        // The negative PID targets the private process group. The
        // individual kill below covers a process that left the group.
        //
        // SAFETY: `child` was spawned with `process_group(0)` and has not been
        // reaped yet, so `pid` identifies its own process group. Checking
        // `pid > 1` guarantees `-pid` never targets PID 0 (caller's group) or
        // -1 (all processes). `libc::kill` takes plain integers and has no
        // Rust memory-safety preconditions.
        unsafe {
            // Best-effort group termination; child may already have exited.
            let _ = libc::kill(-pid, libc::SIGKILL);
        }
    }
    // Best-effort fallback kill; ESRCH if the process already exited is harmless.
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    #[test]
    fn captures_stdout_and_stderr_without_blocking() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let output = run_command_with_mode(
            temp.path(),
            "sh",
            ["-c", "printf out; printf err >&2"],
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
            ["-c", "printf out; printf err >&2"],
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

        let captured = read_stream(reader, false, StreamKind::Stdout).expect("captured bytes");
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
        let output = run_command_with_mode(temp.path(), "sh", ["-c", script], OutputMode::Captured)
            .expect("command output");

        let expected_len = 140 * 1024;
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), expected_len);
        assert_eq!(output.stderr.len(), expected_len);
        assert!(output.stdout.iter().all(|&b| b == b'o'));
        assert!(output.stderr.iter().all(|&b| b == b'e'));
    }
}
