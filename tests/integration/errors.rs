//! How a failed run is reported: exit status, stderr and, with `--json`, one
//! error object on stdout.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::harness::{TestHarness, archive_fixture, rewrite_config, write_stable_override};

struct Case {
    name: &'static str,
    /// Without `--json`, which the test adds for one of the two runs.
    args: &'static [&'static str],
    setup: fn() -> (TestHarness, Option<PathBuf>),
    /// Sent once the run blocks.
    signal: Option<&'static str>,
    kind: &'static str,
    code: i32,
    logged: bool,
}

fn harness(name: &str) -> TestHarness {
    let h = TestHarness::new(&format!("errors-{name}"));
    h.set_next_flake_lock("rev-E", "sha256-hash-E=", "other-E");
    h
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The `git` that the tests run with.
fn real_git() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("git"))
        .find(|path| path.is_file())
        .unwrap()
}

fn invalid_config() -> (TestHarness, Option<PathBuf>) {
    let h = harness("invalid-config");
    rewrite_config(&h, |config| config.replace("mode =", "modde ="));
    (h, None)
}

fn network_error() -> (TestHarness, Option<PathBuf>) {
    let h = harness("network");
    h.set_state("network-error", "1");
    (h, None)
}

fn release_archive_error() -> (TestHarness, Option<PathBuf>) {
    let h = archive_fixture();
    script(&h.bin_dir.join("curl"), "exit 22");
    (h, None)
}

/// A cache URL with a password and a token, both of which stay secret.
fn secret_cache_error() -> (TestHarness, Option<PathBuf>) {
    let h = archive_fixture();
    rewrite_config(&h, |config| {
        config.replace(
            "cache:https://cache.nixos.org",
            "cache:https://alice:MARKER-SECRET@cache.example.invalid/x?token=MARKER-TOKEN",
        )
    });
    h.git(&["commit", "-am", "test: configure a sensitive cache URL"]);
    h.set_state("inconclusive", "1");
    (h, None)
}

fn killed_command() -> (TestHarness, Option<PathBuf>) {
    let h = harness("killed");
    h.set_state("primary-dry-run", "kill -9 $$");
    (h, None)
}

fn failed_primary_dry_run() -> (TestHarness, Option<PathBuf>) {
    let h = harness("primary-dry-run");
    h.set_state("primary-dry-run", "echo 'error: broken pipe' >&2; exit 1");
    (h, None)
}

fn missing_nix() -> (TestHarness, Option<PathBuf>) {
    let h = harness("missing-nix");
    let path = h.root.join("only-git");
    fs::create_dir(&path).unwrap();
    symlink(real_git(), path.join("git")).unwrap();
    (h, Some(path))
}

fn unwritable_history() -> (TestHarness, Option<PathBuf>) {
    let h = harness("history");
    fs::create_dir_all(h.repo_dir.join(".git/nfu")).unwrap();
    let history = h.repo_dir.join(".git/nfu/history.jsonl");
    fs::write(&history, "").unwrap();
    fs::set_permissions(&history, fs::Permissions::from_mode(0o444)).unwrap();
    (h, None)
}

fn every_step_fails() -> (TestHarness, Option<PathBuf>) {
    let h = harness("every-step");
    h.set_state("rule-rev-E:primary", "cache-miss");
    h.set_state("rule-rev-E:stable", "cache-miss");
    (h, None)
}

fn locked_binary_missing() -> (TestHarness, Option<PathBuf>) {
    let h = harness("locked-binary");
    write_stable_override(&h, "qutebrowser");
    h.set_state("rule-rev-init:stable", "cache-miss");
    (h, None)
}

fn blocked_nix() -> (TestHarness, Option<PathBuf>) {
    let h = harness("blocked-nix");
    h.set_state("block-update", "1");
    (h, None)
}

/// A `git` that blocks on the commands whose arguments contain `call`.
fn blocked_git(name: &str, call: &str) -> (TestHarness, Option<PathBuf>) {
    let h = harness(name);
    script(
        &h.bin_dir.join("git"),
        &format!(
            "case \"$*\" in *'{call}'*) : > '{}'; exec sleep 60 ;; esac\nexec '{}' \"$@\"",
            h.state_dir.join("active-worktree").display(),
            real_git().display(),
        ),
    );
    (h, None)
}

fn blocked_worktree_add() -> (TestHarness, Option<PathBuf>) {
    blocked_git("blocked-worktree", "worktree add")
}

fn blocked_discovery() -> (TestHarness, Option<PathBuf>) {
    blocked_git("blocked-discovery", "rev-parse --show-toplevel")
}

fn plain() -> (TestHarness, Option<PathBuf>) {
    (harness("plain"), None)
}

const CASES: &[Case] = &[
    Case {
        name: "init over an existing configuration",
        args: &["init"],
        setup: plain,
        signal: None,
        kind: "failure",
        code: 1,
        logged: false,
    },
    Case {
        name: "rollback of an unknown input",
        args: &["rollback", "--input", "unknown"],
        setup: plain,
        signal: None,
        kind: "failure",
        code: 1,
        logged: false,
    },
    Case {
        name: "invalid configuration",
        args: &["status"],
        setup: invalid_config,
        signal: None,
        kind: "failure",
        code: 1,
        logged: false,
    },
    Case {
        name: "network error",
        args: &["update"],
        setup: network_error,
        signal: None,
        kind: "network",
        code: 3,
        logged: true,
    },
    Case {
        name: "release archive error",
        args: &["update"],
        setup: release_archive_error,
        signal: None,
        kind: "network",
        code: 3,
        logged: true,
    },
    Case {
        name: "secret cache URL",
        args: &["update"],
        setup: secret_cache_error,
        signal: None,
        kind: "network",
        code: 3,
        logged: true,
    },
    Case {
        name: "killed command",
        args: &["update"],
        setup: killed_command,
        signal: None,
        kind: "machine",
        code: 3,
        logged: true,
    },
    Case {
        name: "failed primary dry run",
        args: &["update"],
        setup: failed_primary_dry_run,
        signal: None,
        kind: "machine",
        code: 3,
        logged: true,
    },
    Case {
        name: "missing nix",
        args: &["update"],
        setup: missing_nix,
        signal: None,
        kind: "machine",
        code: 3,
        logged: true,
    },
    Case {
        name: "file system error",
        args: &["build"],
        setup: unwritable_history,
        signal: None,
        kind: "machine",
        code: 3,
        logged: true,
    },
    Case {
        name: "every fallback step failed",
        args: &["update"],
        setup: every_step_fails,
        signal: None,
        kind: "no-acceptable-source",
        code: 4,
        logged: true,
    },
    Case {
        name: "locked binary missing",
        args: &["build"],
        setup: locked_binary_missing,
        signal: None,
        kind: "no-acceptable-source",
        code: 4,
        logged: true,
    },
    Case {
        name: "SIGINT during a Nix call",
        args: &["update"],
        setup: blocked_nix,
        signal: Some("-INT"),
        kind: "interrupted",
        code: 130,
        logged: false,
    },
    Case {
        name: "SIGTERM during a Nix call",
        args: &["update"],
        setup: blocked_nix,
        signal: Some("-TERM"),
        kind: "interrupted",
        code: 143,
        logged: false,
    },
    Case {
        name: "SIGINT while finding the repository",
        args: &["status"],
        setup: blocked_discovery,
        signal: Some("-INT"),
        kind: "interrupted",
        code: 130,
        logged: false,
    },
    Case {
        name: "SIGHUP during a git call",
        args: &["update"],
        setup: blocked_worktree_add,
        signal: Some("-HUP"),
        kind: "interrupted",
        code: 129,
        logged: false,
    },
];

fn run(h: &TestHarness, path: Option<&Path>, args: &[&str], signal: Option<&str>) -> Output {
    let mut command = h.nfu_command(args);
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let Some(signal) = signal else {
        return command.output().unwrap();
    };
    let marker = h.state_dir.join("active-worktree");
    let _ = fs::remove_file(&marker);
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait(&mut child, "nfu to block", |_| marker.is_file());
    assert!(
        Command::new("kill")
            .args([signal, &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    wait(&mut child, "nfu to exit", |child| {
        child.try_wait().unwrap().is_some()
    });
    child.wait_with_output().unwrap()
}

fn wait(
    child: &mut std::process::Child,
    what: &str,
    mut ready: impl FnMut(&mut std::process::Child) -> bool,
) {
    let started = Instant::now();
    while !ready(child) {
        if started.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out waiting for {what}");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn every_kind_of_failure_has_its_status_and_its_json_object() {
    for case in CASES {
        let name = case.name;
        let (h, path) = (case.setup)();
        let path = path.as_deref();

        let json_args = [case.args, &["--json"]].concat();
        let out = run(&h, path, &json_args, case.signal);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(case.code), "{name}: {stderr}");
        // Parsing fails on anything besides the one object.
        let report: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|error| panic!("{name}: {error}\n{stderr}"));
        let error = &report["error"];
        assert_eq!(report.as_object().unwrap().len(), 1, "{name}: {report}");
        assert_eq!(
            error.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["kind", "logPath", "message"],
            "{name}"
        );
        assert_eq!(error["kind"], case.kind, "{name}: {report}");
        let message = error["message"].as_str().unwrap();
        assert!(!message.is_empty(), "{name}");
        assert!(stderr.contains(message), "{name}: {report}\n{stderr}");
        let mut texts = vec![String::from_utf8_lossy(&out.stdout).into_owned(), stderr];
        if case.logged {
            let log = Path::new(error["logPath"].as_str().unwrap_or_else(|| {
                panic!("{name}: no log path in {report}");
            }));
            texts.push(fs::read_to_string(log).unwrap_or_else(|e| panic!("{name}: {e}")));
        } else {
            assert!(error["logPath"].is_null(), "{name}: {report}");
        }

        let out = run(&h, path, case.args, case.signal);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(case.code), "{name}: {stderr}");
        assert!(out.stdout.is_empty(), "{name}");
        assert!(stderr.contains("error:"), "{name}: {stderr}");
        texts.push(stderr);

        for marker in ["MARKER-SECRET", "MARKER-TOKEN", "alice"] {
            assert!(
                texts.iter().all(|text| !text.contains(marker)),
                "{name} leaked {marker}: {texts:?}"
            );
        }
    }
}

#[test]
fn a_usage_error_stays_text_even_with_json() {
    let h = harness("usage");
    let out = h.run_nfu(&["update", "--locked", "--input", "nixpkgs", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(!out.stderr.is_empty());
}
