//! How a failed run is reported: exit status, stderr and, with `--json`, one
//! error object on stdout.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::harness::{
    TestHarness, archive_fixture, failure, set_in_entry, success, write_stable_override,
};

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
    set_in_entry(&h, "packages/modde", "auto".into());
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
    set_in_entry(
        &h,
        "fallback/order",
        serde_json::json!([
            "primary",
            "cache:https://alice:MARKER-SECRET@cache.example.invalid/x?token=MARKER-TOKEN",
            "last_known_good"
        ]),
    );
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

/// Makes the fake Nix fail as it recorded from a real one.
fn fail_as_recorded(h: &TestHarness, state: &str, fixture: &str) {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/nix-output");
    h.set_state(
        state,
        &format!("cat '{fixtures}/{fixture}.stderr' >&2; exit 1"),
    );
}

fn full_disk_in_a_fallback_step() -> (TestHarness, Option<PathBuf>) {
    let h = harness("fallback-disk");
    h.set_state("rule-rev-E:primary", "cache-miss");
    fail_as_recorded(&h, "override-dry-run", "disk-full-writing");
    (h, None)
}

fn daemon_gone_during_a_build() -> (TestHarness, Option<PathBuf>) {
    let h = harness("build-daemon");
    fail_as_recorded(&h, "target-build", "daemon-unreachable");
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

fn leftover_toml() -> (TestHarness, Option<PathBuf>) {
    let h = harness("leftover-toml");
    fs::write(h.repo_dir.join("nfu.toml"), "version = 1\n").unwrap();
    (h, None)
}

fn plain() -> (TestHarness, Option<PathBuf>) {
    (harness("plain"), None)
}

const CASES: &[Case] = &[
    Case {
        name: "init next to a leftover nfu.toml",
        args: &["init"],
        setup: leftover_toml,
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
        name: "full disk in a fallback step",
        args: &["update"],
        setup: full_disk_in_a_fallback_step,
        signal: None,
        kind: "machine",
        code: 3,
        logged: true,
    },
    Case {
        name: "daemon gone during a build",
        args: &["build"],
        setup: daemon_gone_during_a_build,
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

#[test]
fn repository_discovery_names_its_cause() {
    let h = harness("discovery");
    let outside = h.root.join("outside");
    let empty = h.root.join("no-programs");
    let bare = h.root.join("without-flake");
    for directory in [&outside, &empty, &bare] {
        fs::create_dir(directory).unwrap();
    }
    assert!(
        Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&bare)
            .status()
            .unwrap()
            .success()
    );
    let status = |directory: &Path, env: &[(&str, &str)]| {
        let mut command = h.nfu_command(&["status", "--json"]);
        command
            .current_dir(directory)
            .env_remove("FLAKE")
            .env("GIT_CEILING_DIRECTORIES", &h.root)
            // The user's settings could trust every repository.
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(env.iter().copied());
        command.output().unwrap()
    };
    let failed = |out: Output, code: i32, kind: &str| {
        let message = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(code), "{message}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["error"]["kind"], kind, "{report}");
        message
    };
    let hint = "run nfu inside a Git flake repository";

    let message = failed(
        status(&h.repo_dir, &[("PATH", empty.to_str().unwrap())]),
        3,
        "machine",
    );
    assert!(message.contains("failed to start 'git'"), "{message}");

    let owned = [("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")];
    let message = failed(status(&h.repo_dir, &owned), 1, "failure");
    assert!(message.contains("safe.directory"), "{message}");
    assert!(!message.contains(hint), "{message}");

    // FLAKE does not replace a repository that is there and can't be read.
    let other = h.repo_dir.to_str().unwrap();
    let broken = h.root.join("broken");
    fs::create_dir(&broken).unwrap();
    fs::write(broken.join(".git"), "gitdir: /nonexistent\n").unwrap();
    let message = failed(status(&broken, &[("FLAKE", other)]), 1, "failure");
    assert!(
        message.contains("git rev-parse --show-toplevel failed") && message.contains("broken"),
        "{message}"
    );

    let message = failed(status(&bare, &[]), 1, "failure");
    assert!(message.contains("flake.nix not found"), "{message}");

    // An empty FLAKE is an unset one.
    for env in [&[][..], &[("FLAKE", "")][..]] {
        let message = failed(status(&outside, env), 1, "failure");
        assert!(message.contains(hint), "{message}");
        assert!(!message.contains("flake.nix not found"), "{message}");
    }

    for (flake, cause) in [
        (h.root.join("absent"), "not an accessible directory"),
        (outside.clone(), "not a git repository"),
        (bare, "flake.nix not found"),
    ] {
        let flake = flake.to_str().unwrap();
        let env = [("FLAKE", flake), ("LC_ALL", "C")];
        let message = failed(status(&outside, &env), 1, "failure");
        assert!(
            message.contains(&format!("invalid FLAKE '{flake}'")) && message.contains(cause),
            "{message}"
        );
    }

    // FLAKE is only a fallback for the current directory.
    let repo = h.repo_dir.to_str().unwrap();
    success(status(&outside, &[("FLAKE", repo)]));
    success(status(&h.repo_dir, &[("FLAKE", "/absent")]));
}

#[test]
fn an_unreadable_answer_of_nix_stops_the_run_without_blaming_a_package() {
    for (part, answer, cause) in [
        (
            "in discovery.discoverExplicit",
            r#"[{"attr":1}]"#,
            "invalid discovered packages payload",
        ),
        (
            "What nfu asks about packages",
            "[]",
            "not one answer for each package",
        ),
        (
            "What nfu asks about packages",
            r#"[{"failed":"other"}]"#,
            "data did not match any variant",
        ),
    ] {
        let h = archive_fixture();
        set_in_entry(
            &h,
            "packages/include",
            serde_json::json!(["qutebrowser", "git", "hello"]),
        );
        let locks = (h.read_flake_lock(), h.read_nfu_lock());
        h.answer_nix_calls_with(part, answer);

        let stderr = failure(h.run_nfu(&["update"]), 1);
        assert!(
            stderr.contains(&format!("error: could not read the answer of Nix: {cause}")),
            "{stderr}"
        );
        let calls = fs::read_to_string(h.state_dir.join("answered")).unwrap();
        assert_eq!(calls.lines().count(), 1, "{part}");
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
    }
}
