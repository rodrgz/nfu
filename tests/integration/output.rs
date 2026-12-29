use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::harness::{
    FIXTURE_OUT_PATH, SYSTEM_INSTALLABLE, TestHarness, json_success, nix_calls, rewrite_config,
    success, target_realizations,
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
    assert_eq!(
        configure_pty_pair(master.into(), slave.into())
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOTTY),
    );
    for peer in [&mut master_peer, &mut slave_peer] {
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

#[test]
fn verbose_build_classifies_warnings_and_errors_identically_on_pipe_and_pty() {
    for (label, script, expected_class, expected_snippet) in [
        (
            "warning-exit-0",
            "echo 'warning: unable to download from simulated cache' >&2\nexit 0\n",
            "Classification: NetworkInconclusive",
            "warning: unable to download from simulated cache",
        ),
        (
            "error-exit-1",
            "echo 'error: builder failed' >&2\nexit 1\n",
            "Classification: EvalOrBuildFailure",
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
        let locked_override = "{\n  \"overrides\": {\n    \"qutebrowser\": {\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\",\n      \"source\": \"input\"\n    }\n  },\n  \"version\": 1\n}\n";
        fs::write(h.repo_dir.join("nfu.lock"), locked_override).unwrap();
        h.git(&[
            "commit",
            "-am",
            "chore: configure custom build command and active override",
        ]);

        // 1. Pipe execution
        let pipe_out = h.run_nfu(&["build", "-v"]);
        assert_eq!(pipe_out.status.code(), Some(1), "pipe {label}");
        assert_eq!(h.read_nfu_lock(), locked_override, "pipe {label} lock");
        let pipe_log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
        assert!(
            pipe_log.contains(expected_class),
            "pipe {label}: {pipe_log}"
        );
        assert!(
            pipe_log.contains(expected_snippet),
            "pipe {label}: {pipe_log}"
        );

        // 2. Interactive PTY execution (`stderr.is_terminal() == true`)
        fs::remove_file(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
        let (pty_status, pty_bytes) = run_in_pty(h.nfu_command(&["build", "-v"]));
        assert_eq!(pty_status.code(), Some(1), "pty {label}");
        assert_eq!(h.read_nfu_lock(), locked_override, "pty {label} lock");
        let pty_log = fs::read_to_string(h.repo_dir.join(".git/nfu/last-failure.log")).unwrap();
        assert!(pty_log.contains(expected_class), "pty {label}: {pty_log}");
        assert!(pty_log.contains(expected_snippet), "pty {label}: {pty_log}");
        let pty_text = String::from_utf8_lossy(&pty_bytes);
        assert!(
            pty_text.contains(expected_snippet),
            "pty stream {label}: {pty_text}"
        );
    }
}

#[test]
fn verbose_tee_interrupt_cleans_descendants_and_worktree_on_pipe_and_pty() {
    for use_pty in [false, true] {
        for signal in ["-INT", "-TERM"] {
            let h = TestHarness::new(&format!("tee-int-{use_pty}-{signal}"));
            let marker = h.state_dir.join("descendant-marker");
            let builder = h.bin_dir.join("slow-build");
            fs::write(
                &builder,
                format!(
                    "#!/bin/sh\nsleep 60 &\ndesc=$!\nprintf '%s\\n%s\\n' \"$desc\" \"$PWD\" > \"{}\"\nwait\n",
                    marker.display()
                ),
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
            h.git(&["commit", "-am", "chore: configure slow build command"]);
            let pre_nfu = h.read_nfu_lock();

            let (mut child, pty_reader) = if use_pty {
                let (c, r) = spawn_with_pty(h.nfu_command(&["build", "-v"]));
                (c, Some(r))
            } else {
                let mut cmd = h.nfu_command(&["build", "-v"]);
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                (cmd.spawn().unwrap(), None)
            };

            let start = Instant::now();
            let (desc_pid, worktree) = loop {
                if let Ok(raw) = fs::read_to_string(&marker) {
                    let mut lines = raw.lines();
                    if let (Some(pid_str), Some(wt_str)) = (lines.next(), lines.next())
                        && !pid_str.trim().is_empty()
                        && !wt_str.trim().is_empty()
                    {
                        break (pid_str.trim().to_owned(), PathBuf::from(wt_str.trim()));
                    }
                }
                if start.elapsed() > Duration::from_secs(10) || child.try_wait().unwrap().is_some()
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("slow-build marker was not written (pty={use_pty}, sig={signal})");
                }
                thread::sleep(Duration::from_millis(10));
            };

            assert!(
                Command::new("kill")
                    .args([signal, &child.id().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );

            let start = Instant::now();
            while child.try_wait().unwrap().is_none() {
                if start.elapsed() > Duration::from_secs(5) {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("nfu did not exit after {signal} (pty={use_pty})");
                }
                thread::sleep(Duration::from_millis(10));
            }
            let output = child.wait_with_output().unwrap();
            let stream_text = if let Some(reader) = pty_reader {
                String::from_utf8_lossy(&reader.join().unwrap()).into_owned()
            } else {
                String::from_utf8_lossy(&output.stderr).into_owned()
            };
            assert!(!output.status.success());
            assert!(
                stream_text.contains("interrupt"),
                "pty={use_pty} sig={signal}: {stream_text}"
            );
            assert!(
                !worktree.parent().unwrap().exists(),
                "worktree still exists: {}",
                worktree.display()
            );
            assert!(
                !h.git(&["worktree", "list", "--porcelain"])
                    .contains("nfu-worktree-")
            );
            assert_eq!(h.read_nfu_lock(), pre_nfu);

            // Confirm background descendant in the private process group was terminated.
            let alive = Command::new("kill")
                .args(["-0", &desc_pid])
                .output()
                .unwrap();
            assert!(
                !alive.status.success(),
                "descendant {desc_pid} survived {signal}"
            );
        }
    }

    // Also verify >128 KiB interleaved stdout + stderr succeeds under live `nfu build -v`.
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
        assert!(stderr.contains("resolved via nixpkgs-stable"), "{stderr}");
        observed.push(phases);
    }
    assert_eq!(observed[0], observed[1]);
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
