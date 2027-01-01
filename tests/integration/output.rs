use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::harness::{
    FIXTURE_OUT_PATH, SYSTEM_INSTALLABLE, TestHarness, history_records, json_success, nix_calls,
    rewrite_config, stable_override_bytes, success, target_realizations,
};

#[test]
fn verbose_build_in_pipe_preserves_network_diagnostic_and_aborts_fallback() {
    let h = TestHarness::new("verbose-network");
    h.set_next_flake_lock("rev-N", "sha256-hash-N=", "other-N");
    h.set_state("rule-rev-N:primary", "cache-miss");
    h.set_state("build-rev-N:primary", "network");
    let config_path = h.repo_dir.join("nfu.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[packages.policy.qutebrowser]\nallow_local_build = true\n");
    fs::write(config_path, config).unwrap();

    success(h.run_nfu(&["update"]));
    let before = h.read_flake_lock();
    let out = h.run_nfu(&["build", "-v"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stderr.to_lowercase().contains("network") || stderr.contains("Couldn't resolve host"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Couldn't resolve host name (6)"),
        "{stderr}"
    );
    assert!(
        stdout.contains("checking substituter for rev-N:primary"),
        "{stdout}"
    );
    assert!(!stderr.contains("Probing fallback"), "{stderr}");
    assert_eq!(h.read_flake_lock(), before);
    assert!(!h.read_nfu_lock().contains("qutebrowser"));

    let log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
    assert!(log.contains("Classification: NetworkInconclusive"), "{log}");
    assert!(log.contains("Couldn't resolve host name (6)"), "{log}");
    assert!(log.contains("build ended without a cache result"), "{log}");
    assert!(
        log.contains("checking substituter for rev-N:primary"),
        "{log}"
    );
}

fn open_pty_pair() -> io::Result<(File, OwnedFd)> {
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: the two output pointers are distinct and writable. Null pointers
    // request no terminal name, termios settings, or window size.
    let result = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: success transfers ownership of two newly opened descriptors.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    configure_pty_pair(master, slave)
}

fn configure_pty_pair(master: OwnedFd, slave: OwnedFd) -> io::Result<(File, OwnedFd)> {
    for fd in [&master, &slave] {
        // SAFETY: fd is open for this call and F_SETFD takes one integer argument.
        let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: slave is an owned, open descriptor for the duration of the call.
    if unsafe { libc::isatty(slave.as_raw_fd()) } != 1 {
        return Err(io::Error::last_os_error());
    }
    Ok((File::from(master), slave))
}

fn spawn_with_pty(mut command: Command) -> (std::process::Child, thread::JoinHandle<Vec<u8>>) {
    let (mut master, slave) = open_pty_pair().expect("open and configure PTY");
    let slave_in = slave.try_clone().unwrap();
    let slave_out = slave.try_clone().unwrap();
    command
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave));
    let child = command.spawn().expect("spawn in PTY");
    drop(command);
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match master.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(err) if err.raw_os_error() == Some(libc::EIO) => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => panic!("PTY master read error: {err}"),
            }
        }
        buf
    });
    (child, reader)
}

/// Like `spawn_with_pty`, but the PTY is also the controlling terminal, as
/// under a shell. Only then do background readers of the terminal get stopped.
fn spawn_with_controlling_terminal(
    mut command: Command,
) -> (std::process::Child, thread::JoinHandle<Vec<u8>>) {
    // SAFETY: setsid and ioctl are async-signal-safe. Stdin is already the PTY
    // when the closure runs.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    spawn_with_pty(command)
}

#[test]
fn a_credential_prompt_fails_at_once_with_guidance() {
    let h = TestHarness::new("credential-prompt");
    h.set_state("prompt-update", "1");
    let (mut child, reader) = spawn_with_controlling_terminal(h.nfu_command(&["update"]));
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            // Interrupt so that nfu removes its worktree and the stopped child.
            let _ = Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status();
            let _ = child.wait();
            panic!("nfu waited for a prompt that nobody can see");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let output = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
    assert_eq!(child.wait().unwrap().code(), Some(1), "{output}");
    assert!(
        output.contains("could not read Username") || output.contains("Failed to fetch"),
        "{output}"
    );
    assert!(output.contains("ssh-agent"), "{output}");
    assert!(output.contains("access-tokens"), "{output}");
}

fn run_in_pty(command: Command) -> (ExitStatus, Vec<u8>) {
    let (mut child, reader) = spawn_with_pty(command);
    let status = child.wait().expect("wait PTY child");
    let output = reader.join().expect("join PTY reader");
    (status, output)
}

#[test]
fn parallel_pty_pairs_keep_each_stream_separate() {
    const COUNT: usize = 8;
    let barrier = std::sync::Barrier::new(COUNT);
    thread::scope(|scope| {
        for index in 0..COUNT {
            let barrier = &barrier;
            scope.spawn(move || {
                use std::io::Write as _;

                barrier.wait();
                let (mut master, slave) = open_pty_pair().unwrap();
                let marker = format!("pty-{index}");
                let mut slave = File::from(slave);
                slave.write_all(marker.as_bytes()).unwrap();
                let mut pollfd = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: pollfd is a live record for the master's owned descriptor.
                let ready = unsafe { libc::poll(&raw mut pollfd, 1, 2_000) };
                if ready > 0 && pollfd.revents & libc::POLLIN != 0 {
                    let mut bytes = [0; 32];
                    let count = master.read(&mut bytes).unwrap();
                    assert_eq!(&bytes[..count], marker.as_bytes());
                } else {
                    panic!(
                        "PTY {index} did not receive its marker: {ready}, {}",
                        pollfd.revents
                    );
                }
            });
        }
    });
}

#[test]
fn pty_configuration_failure_closes_both_descriptors() {
    use std::os::unix::net::UnixStream;

    let (master, mut master_peer) = UnixStream::pair().unwrap();
    let (slave, mut slave_peer) = UnixStream::pair().unwrap();
    // macOS rejects socket options once the other end is closed.
    for peer in [&master_peer, &slave_peer] {
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    }
    // The error for a socket that is not a terminal differs between systems.
    configure_pty_pair(master.into(), slave.into()).unwrap_err();
    for peer in [&mut master_peer, &mut slave_peer] {
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

pub(super) fn wait_until(description: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
pub(super) fn process_is_running(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !matches!(stat.rsplit_once(") ").unwrap().1.as_bytes()[0], b'Z' | b'X'),
        // `ESRCH`: the process ended between the open and the read.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            false
        }
        Err(error) => panic!("read process {pid} state: {error}"),
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn process_is_running(pid: u32) -> bool {
    let result = Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8(result.stdout).unwrap();
    let state = state.trim_start();
    !state.is_empty() && !state.starts_with('Z')
}

struct DrainTestProcess {
    child: Option<Child>,
    pty_reader: Option<thread::JoinHandle<Vec<u8>>>,
    release: PathBuf,
}

impl DrainTestProcess {
    fn spawn(h: &TestHarness, use_pty: bool) -> Self {
        let mut command = h.nfu_command(&["build", "-v"]);
        let (child, pty_reader) = if use_pty {
            let (child, reader) = spawn_with_pty(command);
            (child, Some(reader))
        } else {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            (command.spawn().unwrap(), None)
        };
        Self {
            child: Some(child),
            pty_reader,
            release: h.state_dir.join("release"),
        }
    }

    fn finish(&mut self) -> (ExitStatus, String) {
        let child = self.child.as_mut().unwrap();
        wait_until("nfu to finish", || child.try_wait().unwrap().is_some());
        let output = self.child.take().unwrap().wait_with_output().unwrap();
        let text = if let Some(reader) = self.pty_reader.take() {
            wait_until("PTY output to close", || reader.is_finished());
            String::from_utf8_lossy(&reader.join().unwrap()).into_owned()
        } else {
            [output.stdout, output.stderr]
                .iter()
                .map(|bytes| String::from_utf8_lossy(bytes))
                .collect()
        };
        (output.status, text)
    }
}

impl Drop for DrainTestProcess {
    fn drop(&mut self) {
        // Let the fixture descendant exit even when the CLI leaves its group running.
        let _ = fs::write(&self.release, "");
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn configure_drain_builder(h: &TestHarness, held_stream: &str, keep_leader_alive: bool) {
    let builder = h.bin_dir.join("drain-build");
    let redirect = if held_stream == "stdout" {
        "2>/dev/null"
    } else {
        ">/dev/null"
    };
    let fd = if held_stream == "stdout" { 1 } else { 2 };
    let wait = if keep_leader_alive {
        "wait \"$descendant\""
    } else {
        ""
    };
    fs::write(
        &builder,
        format!(
            r#"#!/bin/sh
(
    count=0
    while [ ! -f "{state}/release" ] && [ "$count" -lt 600 ]; do
        sleep 0.05
        count=$((count + 1))
    done
    printf '%s\n' "tail from {held_stream}" >&{fd}
) </dev/null {redirect} &
descendant=$!
printf '%s\n%s\n%s\n' "$$" "$descendant" "$PWD" > "{state}/marker.tmp"
mv "{state}/marker.tmp" "{state}/marker"
{wait}
exec nix build "$@"
"#,
            state = h.state_dir.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)).unwrap();
    rewrite_config(h, |config| {
        format!(
            "build_command = [\"{}\", \"{{target}}\"]\n{config}",
            builder.display()
        )
    });
}

fn drain_builder_state(h: &TestHarness) -> (u32, u32, PathBuf) {
    let marker = h.state_dir.join("marker");
    wait_until("the builder process marker", || marker.is_file());
    let state = fs::read_to_string(marker).unwrap();
    let mut lines = state.lines();
    let leader = lines.next().unwrap().parse().unwrap();
    let descendant = lines.next().unwrap().parse().unwrap();
    let worktree = PathBuf::from(lines.next().unwrap());
    (leader, descendant, worktree)
}

fn assert_run_lock_available(repo: &Path) {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(repo.join(".git/nfu/run.lock"))
        .unwrap();
    lock.try_lock().expect("nfu released run.lock");
}

fn verify_supervised_build_failure(signal: Option<&str>, keep_leader_alive: bool) {
    thread::scope(|scope| {
        for use_pty in [false, true] {
            for held_stream in ["stdout", "stderr"] {
                scope.spawn(move || {
                    let h = TestHarness::new("drain-after-exit");
                    configure_drain_builder(&h, held_stream, keep_leader_alive);
                    let locks = (h.read_flake_lock(), h.read_nfu_lock());
                    let mut test = DrainTestProcess::spawn(&h, use_pty);
                    let (leader, descendant, worktree) = drain_builder_state(&h);
                    if keep_leader_alive {
                        assert!(process_is_running(leader));
                    } else {
                        wait_until("the direct child to exit", || !process_is_running(leader));
                    }
                    assert!(process_is_running(descendant));
                    if let Some(signal) = signal {
                        let child = test.child.as_mut().unwrap();
                        assert!(
                            child.try_wait().unwrap().is_none(),
                            "nfu exited before the signal"
                        );
                        assert!(
                            Command::new("kill")
                                .args([signal, &child.id().to_string()])
                                .status()
                                .unwrap()
                                .success()
                        );
                    }
                    let (status, output) = test.finish();
                    let code = match signal {
                        Some("-INT") => 130,
                        Some("-TERM") => 143,
                        Some(other) => panic!("unexpected signal {other}"),
                        // Output left open: nothing was decided.
                        None => 3,
                    };
                    assert_eq!(
                        status.code(),
                        Some(code),
                        "{use_pty}, {held_stream}: {output}"
                    );
                    if signal.is_some() {
                        assert!(output.contains("interrupt"), "{output}");
                    } else {
                        assert!(
                            output.contains("output drain timed out")
                                && output.contains(held_stream),
                            "{output}"
                        );
                    }
                    wait_until("the supervised descendant to exit", || {
                        !process_is_running(descendant)
                    });
                    assert_run_lock_available(&h.repo_dir);
                    assert!(
                        !worktree.parent().unwrap().exists(),
                        "{}",
                        worktree.display()
                    );
                    assert!(
                        !h.git(&["worktree", "list", "--porcelain"])
                            .contains("nfu-worktree-")
                    );
                    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
                    assert!(!h.repo_dir.join(".git/nfu/history.jsonl").exists());
                });
            }
        }
    });
}

#[test]
fn output_drain_timeout_cleans_descendants_after_the_direct_child_exits() {
    verify_supervised_build_failure(None, false);
}

#[test]
fn signals_during_output_drain_clean_descendants_after_the_direct_child_exits() {
    verify_supervised_build_failure(Some("-INT"), false);
    verify_supervised_build_failure(Some("-TERM"), false);
}

#[test]
fn output_drain_preserves_tail_and_leaves_a_live_build_unlimited() {
    for keep_leader_alive in [false, true] {
        let h = TestHarness::new("drain-controls");
        configure_drain_builder(&h, "stderr", keep_leader_alive);
        let mut test = DrainTestProcess::spawn(&h, true);
        let (leader, _, _) = drain_builder_state(&h);
        if keep_leader_alive {
            thread::sleep(Duration::from_secs(6));
            assert!(process_is_running(leader));
        } else {
            wait_until("the direct child to exit", || !process_is_running(leader));
        }
        fs::write(&test.release, "").unwrap();
        let (status, output) = test.finish();
        assert!(status.success(), "{output}");
        assert!(output.contains("tail from stderr"), "{output}");
    }
}

#[test]
fn verbose_build_classifies_warnings_and_errors_identically_on_pipe_and_pty() {
    for (label, script, expected_class, expected_snippet) in [
        // A target build that exits 0 succeeded, whatever it warned about.
        (
            "warning-exit-0",
            "echo 'warning: unable to download from simulated cache' >&2\nexec nix build \"$@\"\n",
            None,
            "warning: unable to download from simulated cache",
        ),
        (
            "error-exit-1",
            "echo 'error: builder failed' >&2\nexit 1\n",
            Some("Classification: EvalOrBuildFailure"),
            "error: builder failed",
        ),
    ] {
        let h = TestHarness::new(&format!("tee-{label}"));
        let builder = h.bin_dir.join("custom-build");
        fs::write(&builder, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)).unwrap();

        let toml_path = h.repo_dir.join("nfu.toml");
        let toml = fs::read_to_string(&toml_path).unwrap();
        fs::write(
            &toml_path,
            format!(
                "build_command = [\"{}\", \"{{target}}\"]\n{toml}",
                builder.display()
            ),
        )
        .unwrap();
        let locked_override = format!("{}\n", stable_override_bytes("qutebrowser"));
        fs::write(h.repo_dir.join("nfu.lock"), &locked_override).unwrap();
        h.git(&[
            "commit",
            "-am",
            "chore: configure custom build command and active override",
        ]);

        let exit_code = i32::from(expected_class.is_some());
        let log_path = h.repo_dir.join(".git/nfu/last-failure.log");
        let check_outcome = |mode: &str| {
            assert_eq!(h.read_nfu_lock(), locked_override, "{mode} {label} lock");
            if let Some(class) = expected_class {
                let log = fs::read_to_string(&log_path).unwrap();
                assert!(log.contains(class), "{mode} {label}: {log}");
                assert!(log.contains(expected_snippet), "{mode} {label}: {log}");
                fs::remove_file(&log_path).unwrap();
            } else {
                assert!(!log_path.exists(), "{mode} {label}");
            }
        };

        // 1. Pipe execution
        let pipe_out = h.run_nfu(&["build", "-v"]);
        assert_eq!(pipe_out.status.code(), Some(exit_code), "pipe {label}");
        check_outcome("pipe");

        // 2. Interactive PTY execution (`stderr.is_terminal() == true`)
        let (pty_status, pty_bytes) = run_in_pty(h.nfu_command(&["build", "-v"]));
        assert_eq!(pty_status.code(), Some(exit_code), "pty {label}");
        check_outcome("pty");
        if expected_class.is_none() {
            assert_eq!(history_records(&h).len(), 2, "one receipt per build");
        }
        let pty_text = String::from_utf8_lossy(&pty_bytes);
        assert!(
            pty_text.contains(expected_snippet),
            "pty stream {label}: {pty_text}"
        );
    }
}

#[test]
fn verbose_tee_interrupt_cleans_descendants_and_worktree_on_pipe_and_pty() {
    verify_supervised_build_failure(Some("-INT"), true);
    verify_supervised_build_failure(Some("-TERM"), true);
}

#[test]
fn verbose_tee_drains_large_interleaved_build_output() {
    let h = TestHarness::new("tee-large-interleaved");
    let builder = h.bin_dir.join("flood-build");
    fs::write(
        &builder,
        "#!/bin/sh\no='oooo'; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"; o=\"$o$o$o$o\"\ne='eeee'; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"; e=\"$e$e$e$e\"\ni=0\nwhile [ \"$i\" -lt 140 ]; do printf '%s' \"$o\"; printf '%s' \"$e\" >&2; i=$((i + 1)); done\nexec nix build \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)).unwrap();
    let toml_path = h.repo_dir.join("nfu.toml");
    let toml = fs::read_to_string(&toml_path).unwrap();
    fs::write(
        &toml_path,
        format!(
            "build_command = [\"{}\", \"{{target}}\"]\n{toml}",
            builder.display()
        ),
    )
    .unwrap();
    let out = h.run_nfu(&["build", "-v"]);
    assert!(
        out.status.success(),
        "large tee retry -v failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn update_verbose_reports_decisions_and_timings() {
    let mut observed = Vec::new();
    for args in [["-v", "update"], ["update", "-v"]] {
        let h = TestHarness::new("verbose-update-timings");
        h.set_next_flake_lock("rev-verbose", "sha256-verbose=", "other-verbose");
        h.set_state("rule-rev-verbose:primary", "cache-miss");
        let out = h.run_nfu(&args);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        success(out);
        let mut phases = Vec::new();
        for line in stderr.lines() {
            let lower = line.to_lowercase();
            if lower.contains("input resolution") || lower.contains("fallback resolution") {
                let has_units = line.split_whitespace().any(|word| {
                    let word = word.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != 'µ');
                    ["ns", "µs", "ms", "s"].iter().any(|unit| {
                        word.strip_suffix(unit)
                            .is_some_and(|value| value.parse::<f64>().is_ok())
                    })
                });
                if has_units {
                    phases.push(if lower.contains("input resolution") {
                        "inputs"
                    } else {
                        "fallback"
                    });
                }
            }
        }
        assert_eq!(phases, ["inputs", "fallback"], "{stderr}");
        for detail in ["worktree: ", "order: ", "resolved via nixpkgs-stable"] {
            assert!(stderr.contains(detail), "{stderr}");
        }
        observed.push(phases);
    }
    assert_eq!(observed[0], observed[1]);
}

#[test]
fn update_without_verbose_only_shows_progress() {
    let h = TestHarness::new("quiet-update");
    h.set_next_flake_lock("rev-verbose", "sha256-verbose=", "other-verbose");
    h.set_state("rule-rev-verbose:primary", "cache-miss");
    let out = h.run_nfu(&["update"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    success(out);
    for line in stderr.lines().filter(|line| !line.is_empty()) {
        assert!(
            [
                "[nfu] Resolving flake inputs",
                "[nfu] Discovering managed packages",
                "[nfu] Querying binary cache",
                "[nfu] Probing fallback",
            ]
            .iter()
            .any(|progress| line.starts_with(progress)),
            "{stderr}"
        );
    }
}

#[test]
fn build_reports_progress_on_stderr_and_json_silences_it() {
    let h = TestHarness::new("build-progress");
    for args in [&["build"][..], &["build", "--verbose"]] {
        let out = h.run_nfu(args);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let stdout = success(out);
        assert!(stderr.contains("[nfu] Building 'host'"), "{stderr}");
        assert!(!stdout.contains("[nfu]"), "{stdout}");
    }

    let out = h.run_nfu(&["build", "--json", "--verbose"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    json_success(out);
    assert!(!stderr.contains("[nfu]"), "{stderr}");
}

#[test]
fn build_streams_configured_runner_and_keeps_json_clean() {
    let h = TestHarness::new("build-nom");
    rewrite_config(&h, |cfg| {
        "build_command = [\"nom\", \"build\", \"--no-link\", \"{target}\"]\n".to_owned() + &cfg
    });
    let runner = h.bin_dir.join("nom");
    fs::write(
        &runner,
        "#!/bin/sh\necho nom-live-stdout\necho nom-live-stderr >&2\nexec nix \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();

    let streamed = h.run_nfu(&["build", "-v"]);
    let stderr = String::from_utf8_lossy(&streamed.stderr).into_owned();
    let stdout = success(streamed);
    assert!(stderr.contains("nom-live-stderr"), "{stderr}");
    assert!(stdout.contains("nom-live-stdout"), "{stdout}");
    assert_eq!(stdout.matches(FIXTURE_OUT_PATH).count(), 1, "{stdout}");
    assert_eq!(target_realizations(&nix_calls(&h), SYSTEM_INSTALLABLE), 1);

    h.clear_state("nix-calls");
    // The JSON run uses the standard runner, even when verbose was explicitly requested.
    fs::write(&runner, "#!/bin/sh\nexit 77\n").unwrap();
    let json = json_success(h.run_nfu(&["-v", "build", "--json"]));
    assert_eq!(json["outPaths"], serde_json::json!([FIXTURE_OUT_PATH]));
    assert_eq!(json["outLinks"], serde_json::json!([]));
    assert_eq!(target_realizations(&nix_calls(&h), SYSTEM_INSTALLABLE), 1);
}
