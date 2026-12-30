use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;

use super::failure::FailureKind;
use super::signal;

const POLL_MS: u16 = 25;
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Controls how a subprocess forwards its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// Captures stdout and stderr.
    Captured,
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
    #[error(
        "output drain timed out for '{program}' after {timeout:?} waiting for {streams} after the direct child exited"
    )]
    OutputDrainTimeout {
        program: String,
        timeout: Duration,
        streams: &'static str,
    },
}

impl ProcessError {
    pub(crate) const fn kind(&self) -> FailureKind {
        match self {
            Self::Spawn { .. }
            | Self::Io { .. }
            | Self::ReaderPanicked { .. }
            | Self::OutputDrainTimeout { .. } => FailureKind::Machine,
            Self::Interrupted { .. } => FailureKind::Interrupted,
        }
    }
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

/// Runs a signal-aware command, always capturing stdout and stderr even when streaming.
pub(crate) fn run_command(
    cwd: &Path,
    program: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    stream_output: bool,
) -> Result<CommandOutput, ProcessError> {
    let mode = if stream_output {
        OutputMode::Tee
    } else {
        OutputMode::Captured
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
    command
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A new session has no controlling terminal, so git or ssh fails at once
    // instead of waiting on a prompt that nfu never shows. The child also leads
    // the process group that is killed with it. Stdin must be null as well: an
    // inherited terminal could become the new session's controlling terminal.
    // SAFETY: setsid is async-signal-safe and the closure touches no memory
    // shared with the parent.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = SupervisedChild {
        child: command.spawn().map_err(|source| ProcessError::Spawn {
            program: program.to_owned(),
            source,
        })?,
        owns_pid: true,
    };
    signal::set_active_group(child.child.id());
    let cancel = CancelReaders(Arc::new(AtomicBool::new(false)));
    let tee = mode == OutputMode::Tee;
    let stdout_reader = spawn_reader(
        child.child.stdout.take(),
        StreamKind::Stdout,
        tee,
        program,
        &cancel,
    )?;
    let stderr_reader = spawn_reader(
        child.child.stderr.take(),
        StreamKind::Stderr,
        tee,
        program,
        &cancel,
    )?;

    wait_for_exit(&mut child, program)?;
    let deadline = Instant::now() + OUTPUT_DRAIN_TIMEOUT;
    loop {
        if signal::is_interrupted() {
            return Err(interrupted(program));
        }
        let streams = match (stdout_reader.is_finished(), stderr_reader.is_finished()) {
            (true, true) => break,
            (false, true) => "stdout",
            (true, false) => "stderr",
            (false, false) => "stdout and stderr",
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProcessError::OutputDrainTimeout {
                program: program.to_owned(),
                timeout: OUTPUT_DRAIN_TIMEOUT,
                streams,
            });
        }
        thread::sleep(remaining.min(Duration::from_millis(u64::from(POLL_MS))));
    }
    let stdout = join_reader(stdout_reader, program)?;
    let stderr = join_reader(stderr_reader, program)?;
    if signal::is_interrupted() {
        return Err(interrupted(program));
    }
    let status = child.reap().map_err(|source| io_err(program, source))?;
    if signal::is_interrupted() {
        return Err(interrupted(program));
    }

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

fn write_and_flush(output: &mut (impl Write + ?Sized), bytes: &[u8]) -> io::Result<()> {
    output.write_all(bytes)?;
    output.flush()
}

struct CancelReaders(Arc<AtomicBool>);

impl Drop for CancelReaders {
    fn drop(&mut self) {
        // Error paths skip joining readers so a blocked Tee destination cannot
        // hold up cleanup. Polling lets readers close pipes held by any writer.
        self.0.store(true, Ordering::Relaxed);
    }
}

struct CancellablePipe<R> {
    stream: R,
    cancelled: Arc<AtomicBool>,
}

impl<R: Read + AsRawFd> Read for CancellablePipe<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !self.cancelled.load(Ordering::Relaxed) {
            let mut fd = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd describes our sole read end of the pipe and the
            // pointer is valid for one pollfd for the duration of the call.
            let ready = unsafe { libc::poll(&raw mut fd, 1, i32::from(POLL_MS)) };
            match ready {
                -1 => return Err(io::Error::last_os_error()),
                0 => (),
                _ => return self.stream.read(buf),
            }
        }
        Ok(0)
    }
}

fn spawn_reader<R: Read + AsRawFd + Send + 'static>(
    stream: Option<R>,
    kind: StreamKind,
    tee: bool,
    program: &str,
    cancel: &CancelReaders,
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
    let pipe = CancellablePipe {
        stream: reader,
        cancelled: Arc::clone(&cancel.0),
    };
    thread::Builder::new()
        .name(format!("nfu-{program}-{stream_name}"))
        .spawn(move || read_stream(pipe, tee, kind))
        .map_err(|source| io_err(program, source))
}

fn read_stream<R: Read>(reader: R, tee: bool, kind: StreamKind) -> Result<Vec<u8>, io::Error> {
    struct StreamSink(StreamKind);
    impl Write for StreamSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write_and_flush(buf)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut sink = StreamSink(kind);
    let tee_sink: Option<&mut dyn Write> = if tee { Some(&mut sink) } else { None };
    read_stream_with(reader, tee_sink)
}

fn read_stream_with<R: Read>(
    mut reader: R,
    mut tee_sink: Option<&mut dyn Write>,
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
        if let Some(sink) = tee_sink.as_deref_mut()
            && write_and_flush(sink, bytes).is_err()
        {
            // Continue capturing even if the downstream consumer closes its pipe.
            tee_sink = None;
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

fn wait_for_exit(child: &mut SupervisedChild, program: &str) -> Result<(), ProcessError> {
    // Most commands are Git calls that take a few milliseconds, and preparation
    // runs hundreds of them. Start with a short pause and double it.
    let mut pause = Duration::from_millis(1);
    loop {
        // Check the sticky flag before observing exit status. A signal racing
        // with a fast child must still unwind as an interruption.
        if signal::is_interrupted() {
            return Err(interrupted(program));
        }
        if child.exited().map_err(|source| io_err(program, source))? {
            return Ok(());
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(u64::from(POLL_MS)));
    }
}

struct SupervisedChild {
    child: Child,
    owns_pid: bool,
}

impl SupervisedChild {
    fn exited(&mut self) -> io::Result<bool> {
        loop {
            // Initialize for platforms that leave siginfo unchanged when no
            // child status is ready. WNOWAIT retains the leader's PID.
            let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
            // SAFETY: info points to writable storage for one siginfo_t. P_PID
            // observes only this direct child, and WNOWAIT does not reap it.
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.child.id() as libc::id_t,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                // SAFETY: the buffer was zero initialized and waitid succeeded.
                return Ok(unsafe { info.assume_init() }.si_signo == libc::SIGCHLD);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                // ECHILD means the kernel can no longer confirm ownership.
                self.owns_pid = false;
                return Err(error);
            }
        }
    }

    fn reap(mut self) -> io::Result<ExitStatus> {
        self.owns_pid = false;
        signal::clear_active_group();
        self.child.wait()
    }
}

impl Drop for SupervisedChild {
    fn drop(&mut self) {
        if !self.owns_pid || self.exited().is_err() {
            signal::clear_active_group();
            return;
        }
        if let Ok(pid) = libc::pid_t::try_from(self.child.id())
            && pid > 1
        {
            // SAFETY: the private group's leader is still our unreaped child.
            // A negative PID below -1 selects only that process group.
            unsafe {
                let _ = libc::kill(-pid, libc::SIGKILL);
            }
        }
        signal::clear_active_group();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
    fn a_short_command_does_not_wait_for_a_whole_poll_interval() {
        let temp = tempfile::tempdir().unwrap();
        // The best of several runs, so that a busy machine can't fail the test.
        let fastest = (0..10)
            .map(|_| {
                let start = Instant::now();
                run_command(temp.path(), "sleep", ["0.002"], false).unwrap();
                start.elapsed()
            })
            .min()
            .unwrap();
        assert!(
            fastest < Duration::from_millis(u64::from(POLL_MS)),
            "{fastest:?}"
        );
    }

    #[test]
    fn captures_output_written_after_the_direct_child_exits() {
        let temp = tempfile::tempdir().unwrap();
        let output = run_command(
            temp.path(),
            "sh",
            [
                "-c",
                "(sleep 0.1; printf tail; printf 'last error' >&2) & exit 0",
            ],
            false,
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"tail");
        assert_eq!(output.stderr, b"last error");
    }

    #[test]
    fn cancelling_a_reader_does_not_require_the_writer_to_close() {
        use std::os::unix::net::UnixStream;

        let (reader, mut writer) = UnixStream::pair().unwrap();
        let cancel = CancelReaders(Arc::new(AtomicBool::new(false)));
        let mut pipe = CancellablePipe {
            stream: reader,
            cancelled: Arc::clone(&cancel.0),
        };
        let (started, ready) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            pipe.read_exact(&mut [0])?;
            started.send(()).unwrap();
            read_stream_with(pipe, None)
        });
        writer.write_all(b"x").unwrap();
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        thread::sleep(Duration::from_millis(u64::from(POLL_MS) * 2));
        drop(cancel);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let cancelled_before_eof = handle.is_finished();
        drop(writer);
        assert_eq!(handle.join().unwrap().unwrap(), b"");
        assert!(cancelled_before_eof);
    }

    #[test]
    fn loss_of_child_status_disarms_group_termination() {
        let mut child = Command::new("sh").arg("-c").arg("exit").spawn().unwrap();
        child.wait().unwrap();
        let mut supervised = SupervisedChild {
            child,
            owns_pid: true,
        };
        assert_eq!(
            supervised.exited().unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(!supervised.owns_pid);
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

    #[test]
    fn tee_drains_large_interleaved_streams_without_deadlock() {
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
        let mut child = Command::new("sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let stdout_pipe = child.stdout.take().expect("stdout pipe");
        let stderr_pipe = child.stderr.take().expect("stderr pipe");

        let out_handle = thread::spawn(move || {
            let mut teed = Vec::new();
            let captured = read_stream_with(stdout_pipe, Some(&mut teed))?;
            Ok::<_, io::Error>((captured, teed))
        });
        let err_handle = thread::spawn(move || {
            let mut teed = Vec::new();
            let captured = read_stream_with(stderr_pipe, Some(&mut teed))?;
            Ok::<_, io::Error>((captured, teed))
        });

        let status = child.wait().expect("wait child");
        assert!(status.success());
        let (cap_out, teed_out) = out_handle.join().unwrap().unwrap();
        let (cap_err, teed_err) = err_handle.join().unwrap().unwrap();
        let expected_len = 140 * 1024;
        assert_eq!(cap_out.len(), expected_len);
        assert_eq!(teed_out, cap_out);
        assert_eq!(cap_err.len(), expected_len);
        assert_eq!(teed_err, cap_err);
    }
}
