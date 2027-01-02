use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::harness::{
    TestHarness, failure, json_failure, json_success, reject_non_regular_files, run_failure,
    success,
};
#[cfg(target_os = "linux")]
use super::output::{process_is_running, wait_until};

/// Waits until the fake nix blocks, and returns the worktree it runs in.
pub(super) fn blocked_worktree(h: &TestHarness, child: &mut Child) -> PathBuf {
    let marker = h.state_dir.join("active-worktree");
    let start = Instant::now();
    loop {
        if let Ok(path) = fs::read_to_string(&marker)
            && !path.trim().is_empty()
        {
            return PathBuf::from(path.trim());
        }
        if start.elapsed() > Duration::from_secs(60) || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("isolated worktree was not created");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn signals_cleanup_the_isolated_worktree() {
    for signal in ["-INT", "-TERM", "-HUP"] {
        let h = TestHarness::new("interrupt");
        h.set_state("block-update", "1");
        let mut child = h
            .nfu_command(&["update", "--dry-run", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let worktree = blocked_worktree(&h, &mut child);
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
                panic!("nfu did not exit after {signal}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let code = match signal {
            "-INT" => 130,
            "-TERM" => 143,
            _ => 129,
        };
        let stderr = json_failure(child.wait_with_output().unwrap(), code);
        assert!(stderr.contains("interrupt"), "{stderr}");
        assert!(
            !worktree.parent().unwrap().exists(),
            "{} still exists",
            worktree.display()
        );
        assert!(
            !h.git(&["worktree", "list", "--porcelain"])
                .contains("nfu-worktree-")
        );
    }
}

#[test]
fn a_hangup_ignored_at_startup_stays_ignored() {
    let h = TestHarness::new("nohup");
    h.set_state("pause-update", "1");
    let mut command = h.nfu_command(&["update", "--dry-run", "--json"]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    // As `nohup` does.
    // SAFETY: signal is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    blocked_worktree(&h, &mut child);
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-HUP", &pid])
            .status()
            .unwrap()
            .success()
    );
    // Give a handler, if one were installed, time to unwind the run.
    thread::sleep(Duration::from_millis(200));
    h.set_state("resume-update", "1");
    success(child.wait_with_output().unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn a_second_signal_kills_the_running_command_and_the_next_run_cleans_up() {
    let h = TestHarness::new("second-signal");
    h.set_state("block-update-tree", "1");
    let mut child = h
        .nfu_command(&["update", "--dry-run", "--json"])
        .env("TMPDIR", &h.root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let worktree = blocked_worktree(&h, &mut child);
    let marker = h.state_dir.join("descendant");
    wait_until("the command's descendant", || marker.is_file());
    let descendant: u32 = fs::read_to_string(marker).unwrap().trim().parse().unwrap();

    // Leave both signals pending on the main thread while nfu is stopped, so
    // that it gets them together. Either one can count as the second.
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let mut status = 0;
    // SAFETY: the calls target only our own child, and status is writable.
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGSTOP), 0);
        assert_eq!(libc::waitpid(pid, &raw mut status, libc::WUNTRACED), pid);
        for signal in [libc::SIGHUP, libc::SIGTERM] {
            assert_eq!(libc::syscall(libc::SYS_tgkill, pid, pid, signal), 0);
        }
        assert_eq!(libc::kill(pid, libc::SIGCONT), 0);
    }
    let exit = child.wait().unwrap();
    let start = Instant::now();
    while process_is_running(descendant) && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    let survived = process_is_running(descendant);
    if survived {
        let _ = Command::new("kill")
            .args(["-KILL", &descendant.to_string()])
            .status();
    }
    assert!(!survived, "the running command outlived nfu");
    assert!(matches!(exit.code(), Some(129 | 143)), "{exit}");

    // The second signal skipped cleanup.
    assert!(worktree.is_dir(), "{}", worktree.display());
    h.clear_state("block-update-tree");
    success(
        h.nfu_command(&["update"])
            .env("TMPDIR", &h.root)
            .output()
            .unwrap(),
    );
    assert!(!worktree.parent().unwrap().exists());
    assert!(
        !h.git(&["worktree", "list", "--porcelain"])
            .contains("nfu-worktree-")
    );
}

/// Kills an update while it uses its worktree, and returns that worktree.
fn abandon_worktree(h: &TestHarness) -> PathBuf {
    h.set_state("pause-update", "1");
    let mut child = h
        .nfu_command(&["update"])
        .env("TMPDIR", &h.root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let worktree = blocked_worktree(h, &mut child);
    child.kill().unwrap();
    child.wait().unwrap();
    // Let the fake nix end too.
    h.set_state("resume-update", "1");
    h.clear_state("pause-update");
    thread::sleep(Duration::from_millis(100));
    h.clear_state("resume-update");
    h.clear_state("active-worktree");
    assert!(worktree.is_dir(), "{}", worktree.display());
    worktree
}

#[test]
fn only_worktrees_that_nfu_added_are_removed() {
    let h = TestHarness::new("abandoned");
    let plain = abandon_worktree(&h);
    // All four are there at once, as if several runs had been killed.
    let records = h.repo_dir.join(".git/nfu/worktrees");
    let record =
        |worktree: &std::path::Path| records.join(worktree.parent().unwrap().file_name().unwrap());
    let add = |name: &str| {
        let path = h.root.join(name);
        h.git(&["worktree", "add", "--detach", path.to_str().unwrap()]);
        path
    };
    let recorded = |name: &str| {
        let path = add(name);
        fs::write(record(&path), path.to_str().unwrap()).unwrap();
        path
    };
    let deleted = recorded("nfu-worktree-deleted/wt");
    fs::remove_dir_all(deleted.parent().unwrap()).unwrap();
    let locked = recorded("nfu-worktree-locked/wt");
    h.git(&["worktree", "lock", locked.to_str().unwrap()]);
    let shared = recorded("nfu-worktree-shared/wt");
    let beside = shared.parent().unwrap().join("notes");
    fs::write(&beside, "mine").unwrap();
    // On a branch by now, so someone uses it.
    let branch = recorded("nfu-worktree-branch/wt");
    h.git(&["-C", branch.to_str().unwrap(), "switch", "-c", "feature"]);
    // Cut short by a crash.
    fs::write(records.join("nfu-worktree-cut"), "/nfu-work").unwrap();

    // A name like those of nfu does not make a worktree its own.
    let mine = [
        add("nfu-worktree-mine/wt"),
        add("nfu-worktree-other/checkout"),
        add("elsewhere/wt"),
    ];
    for path in mine.iter().chain([&branch]) {
        fs::write(path.join("notes"), "uncommitted").unwrap();
    }
    let missing = add("unplugged");
    fs::remove_dir_all(&missing).unwrap();

    success(h.run_nfu(&["update"]));

    let list = h.git(&["worktree", "list", "--porcelain"]);
    for path in [&plain, &deleted, &locked, &shared] {
        assert!(!path.exists(), "{}", path.display());
        assert!(!list.contains(path.to_str().unwrap()), "{list}");
    }
    for path in [&plain, &locked] {
        assert!(!path.parent().unwrap().exists(), "{}", path.display());
    }
    assert_eq!(fs::read_to_string(beside).unwrap(), "mine");
    for path in mine.iter().chain([&branch]) {
        assert_eq!(
            fs::read_to_string(path.join("notes")).unwrap(),
            "uncommitted"
        );
        assert!(list.contains(path.to_str().unwrap()), "{list}");
    }
    // No global prune: the user's own missing worktree stays registered.
    assert!(list.contains("unplugged"), "{list}");
    assert_eq!(fs::read_dir(&records).unwrap().count(), 0);
}

#[test]
fn the_repository_path_can_have_any_byte() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let names: &[&[u8]] = if cfg!(target_os = "linux") {
        &[b"ends in a space ", b"ends in a newline\n", b"caf\xe9"]
    } else {
        &[b"ends in a space "]
    };
    for name in names {
        let h = TestHarness::new("path-bytes");
        h.set_next_flake_lock("rev-B", "sha256-hash-B=", "other-B");
        let checkout = h.root.join(OsStr::from_bytes(name));
        let before = h.read_flake_lock();
        success(
            Command::new("git")
                .args(["clone", "--quiet"])
                .args([&h.repo_dir, &checkout])
                .output()
                .unwrap(),
        );
        for command in ["update", "build", "status", "rollback"] {
            success(
                h.nfu_command(&[command])
                    .current_dir(&checkout)
                    .env("FLAKE", &h.repo_dir)
                    .output()
                    .unwrap(),
            );
            let updated = fs::read_to_string(checkout.join("flake.lock")).unwrap();
            assert_eq!(updated.contains("rev-B"), command != "rollback");
        }
        // FLAKE names another repository, which stays as it was.
        assert_eq!(h.read_flake_lock(), before);
        assert!(!h.repo_dir.join(".git/nfu").exists());
    }
}

#[test]
fn git_hooks_do_not_run_in_the_temporary_worktree() {
    let h = TestHarness::new("hooks");
    let hooks = h.repo_dir.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    let marker = h.state_dir.join("hook-ran");
    fs::write(
        &hook,
        format!("#!/bin/sh\necho ran > '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    success(h.run_nfu(&["update"]));

    assert!(!marker.exists());
}

/// Commits a `secret` submodule to the harness repository.
fn add_submodule(h: &TestHarness) -> PathBuf {
    let origin = h.root.join("secret-origin");
    fs::create_dir(&origin).unwrap();
    fs::write(origin.join("value.nix"), "1\n").unwrap();
    let origin_path = origin.to_str().unwrap();
    h.git(&["-C", origin_path, "init", "-b", "main"]);
    h.git(&["-C", origin_path, "add", "value.nix"]);
    h.git(&[
        "-C",
        origin_path,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "commit",
        "-m",
        "secret",
    ]);
    h.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        origin_path,
        "secret",
    ]);
    h.git(&["commit", "-am", "test: add a submodule"]);
    h.repo_dir.join("secret")
}

#[test]
fn changed_submodules_are_skipped_when_the_flake_ignores_them() {
    for change in ["edited", "committed", "deleted", "removed"] {
        let h = TestHarness::new(&format!("submodule-{change}"));
        let secret = add_submodule(&h);
        match change {
            "edited" => fs::write(secret.join("value.nix"), "2\n").unwrap(),
            "committed" => {
                h.git(&[
                    "-C",
                    "secret",
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "advance",
                ]);
                h.git(&["add", "secret"]);
            }
            "deleted" => fs::remove_dir_all(&secret).unwrap(),
            "removed" => {
                h.git(&["rm", "-f", "secret"]);
            }
            _ => unreachable!(),
        }
        let out = h.run_nfu(&["update"]);
        assert!(
            out.status.success(),
            "{change}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn a_flake_that_reads_submodules_is_refused() {
    let h = TestHarness::new("submodule-refused");
    add_submodule(&h);
    fs::write(
        h.repo_dir.join("flake.nix"),
        "{ inputs.self.submodules = true; outputs = _: {}; }\n",
    )
    .unwrap();
    let locks = (h.read_flake_lock(), h.read_nfu_lock());

    let stderr = failure(h.run_nfu(&["update"]), 1);

    assert!(stderr.contains("inputs.self.submodules"), "{stderr}");
    assert!(stderr.contains("does not support"), "{stderr}");
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
}

#[test]
fn status_rejects_non_regular_configuration_and_locks() {
    reject_non_regular_files(&["status", "--json"], &["flake.lock", "nfu.lock"]);
}

#[test]
fn lock_symlink_out_of_the_checkout_is_rejected() {
    let h = TestHarness::new("lock-path");
    let external = h.root.join("outside.lock");
    let original = h.read_nfu_lock();
    fs::write(&external, &original).unwrap();
    let lock = h.repo_dir.join("nfu.lock");
    fs::remove_file(&lock).unwrap();
    symlink(&external, &lock).unwrap();
    let error = json_failure(h.run_nfu(&["build", "--json"]), 1);
    assert!(error.contains("symbolic link"), "{error}");
    assert_eq!(fs::read_to_string(&external).unwrap(), original);

    fs::remove_file(&lock).unwrap();
    let out = h.run_nfu(&["status", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["lockPresent"], false);
}

#[test]
fn lock_symlink_in_head_is_rejected_even_with_a_regular_local_lock() {
    let h = TestHarness::new("head-lock-link");
    let lock = h.repo_dir.join("nfu.lock");
    let external = h.root.join("external");
    let contents = h.read_nfu_lock();
    fs::write(&external, &contents).unwrap();
    fs::remove_file(&lock).unwrap();
    std::os::unix::fs::symlink(&external, &lock).unwrap();
    h.git(&["commit", "-am", "test: track link as lock"]);
    let out = h.run_nfu(&["init", "--force"]);
    assert_eq!(out.status.code(), Some(1));
    fs::remove_file(&lock).unwrap();
    fs::write(&lock, &contents).unwrap();
    h.set_next_flake_lock("rev-P", "sha256-hash-P=", "other-P");
    let out = h.run_nfu(&["update", "--dry-run", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(external).unwrap(), contents);
}

#[test]
fn cyclic_follows_in_flake_lock_fails_cleanly_without_worktree_leak() {
    let h = TestHarness::new("cyclic-follows");
    fs::write(
        h.repo_dir.join("flake.lock"),
        r#"{
  "nodes": {
    "root": { "inputs": { "a": ["b"], "b": ["a"] } }
  },
  "root": "root",
  "version": 7
}
"#,
    )
    .unwrap();
    let out = h.run_nfu(&["update", "--dry-run", "--input", "a"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cyclic follows")
            || String::from_utf8_lossy(&out.stderr).contains("not found in flake.lock"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(h.git(&["worktree", "list"]).lines().count(), 1);
}

#[test]
fn a_tracked_directory_that_became_a_link_can_be_updated_and_built() {
    let h = TestHarness::new("directory-to-link");
    let directory = h.repo_dir.join("modules/shell");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("default.nix"), "{}").unwrap();
    h.git(&["add", "modules"]);
    h.git(&["commit", "-m", "chore: add a module"]);
    fs::rename(&directory, h.repo_dir.join("shell")).unwrap();
    symlink("../shell", &directory).unwrap();
    h.git(&["add", "modules", "shell"]);

    json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
    json_success(h.run_nfu(&["build", "--json"]));
}

#[test]
fn worktree_tracks_untracked_lock_file_while_respecting_index_and_symlinks() {
    let h = TestHarness::new("untracked-lock-mirror");
    fs::write(h.repo_dir.join("local.nix"), "still-on-disk").unwrap();
    fs::write(h.repo_dir.join("default.nix"), "original").unwrap();
    symlink("target-a", h.repo_dir.join("link.nix")).unwrap();
    h.git(&["add", "local.nix", "default.nix", "link.nix"]);
    h.git(&["commit", "-m", "chore: add tracked files and symlink"]);

    // Untrack nfu.lock and local.nix while leaving both on disk; modify default.nix and symlink.
    h.git(&["rm", "--cached", "nfu.lock", "local.nix"]);
    fs::write(h.repo_dir.join("default.nix"), "unstaged-edit").unwrap();
    fs::remove_file(h.repo_dir.join("link.nix")).unwrap();
    symlink("target-b", h.repo_dir.join("link.nix")).unwrap();
    h.set_state("inspect-untracked-lock", "1");

    let out = h.run_nfu(&["build", "--json"]);
    assert!(
        out.status.success(),
        "retry failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_unreadable_index_aborts_leaving_locks_untouched() {
    let h = TestHarness::new("unreadable-index");
    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();

    fs::write(h.repo_dir.join(".git/index"), b"corrupt-index").unwrap();

    for cmd in [
        vec!["update", "--dry-run", "--json"],
        vec!["update", "--json"],
        vec!["build", "--json"],
    ] {
        let out = h.run_nfu(&cmd);
        assert_eq!(out.status.code(), Some(1), "{cmd:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("git ls-files") && stderr.contains("failed"),
            "{cmd:?}: {stderr}"
        );
        assert_eq!(fs::read(h.repo_dir.join("flake.lock")).unwrap(), pre_flake);
        assert_eq!(fs::read(h.repo_dir.join("nfu.lock")).unwrap(), pre_nfu);
    }
}

#[test]
fn commands_preserve_head_and_index() {
    let h = TestHarness::new("manual-commit-index");
    fs::write(h.repo_dir.join("extra.nix"), "staged contents").unwrap();
    h.git(&["add", "extra.nix"]);
    fs::write(h.repo_dir.join("extra.nix"), "working tree contents").unwrap();
    h.set_next_flake_lock("rev-index", "sha256-index=", "other-index");
    let original = (
        h.git(&["rev-parse", "HEAD"]),
        h.git(&["ls-files", "--stage"]),
    );
    let original_index = fs::read(h.repo_dir.join(".git/index")).unwrap();
    for stage in ["update", "build", "rollback"] {
        success(h.run_nfu(&[stage, "--json"]));
        assert_eq!(h.git(&["rev-parse", "HEAD"]), original.0, "{stage}");
        assert_eq!(h.git(&["ls-files", "--stage"]), original.1, "{stage}");
        assert_eq!(
            fs::read(h.repo_dir.join(".git/index")).unwrap(),
            original_index,
            "{stage}"
        );
    }
}

#[test]
fn invalid_nfu_lock_schema_fails_status_update_and_build_without_mutating_locks() {
    let cases = [
        (
            "unknown-root",
            r#"{"version":1,"targets":{},"extra":true}"#,
            "extra: unknown field `extra`",
        ),
        (
            "unknown-inactive-target",
            r#"{"version":1,"targets":{"host":{"overrides":{},"primary":"nixpkgs"},"inactive":{"overrides":{},"primary":"nixpkgs","extra":null}}}"#,
            "targets.inactive.extra: unknown field `extra`",
        ),
        (
            "target-without-primary",
            r#"{"version":1,"targets":{"host":{"overrides":{"qutebrowser":{"detail":"","reason":"cache-miss","source":"input","input":"nixpkgs-stable"}}}}}"#,
            "targets.host: missing field `primary`",
        ),
        (
            "float-version",
            r#"{"version":1.0,"targets":{}}"#,
            "version",
        ),
        (
            "unknown-locked-field",
            r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"qutebrowser":{"detail":"","reason":"cache-miss","source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","narHash":"sha256-test=","lastModified":1700000000}}}}}}"#,
            "targets.host.overrides.qutebrowser: unknown field `locked.lastModified`",
        ),
        (
            "rewrite-triggering-unknown-override-field",
            r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"qutebrowser":{"detail":"","reason":"cache-miss","source":"input","input":"nixpkgs-stable","extra":"drop-me"}}}}}"#,
            "targets.host.overrides.qutebrowser: unknown field `extra`",
        ),
    ];

    for (label, bad_lock, expected_err) in cases {
        let h = TestHarness::new(&format!("invalid-lock-{label}"));
        h.set_next_flake_lock("rev-rewrite", "sha256-rewrite=", "other-rewrite");
        fs::write(h.repo_dir.join("nfu.lock"), bad_lock).unwrap();
        let before_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
        let before_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();

        for cmd in [
            vec!["status", "--json"],
            vec!["update", "--json"],
            vec!["update", "--locked", "--json"],
            vec!["build", "--json"],
        ] {
            let stderr = run_failure(&h, &cmd, 1);
            assert!(
                stderr.contains(expected_err),
                "{label} {cmd:?}: expected '{expected_err}' in '{stderr}'"
            );
            // Both ways out of a lock from another version of nfu.
            assert!(
                stderr.contains("nix flake update nfu") && stderr.contains("recreate the lock"),
                "{label} {cmd:?}: no way out in '{stderr}'"
            );
            assert_eq!(
                fs::read(h.repo_dir.join("flake.lock")).unwrap(),
                before_flake,
                "{label} {cmd:?} mutated flake.lock"
            );
            assert_eq!(
                fs::read(h.repo_dir.join("nfu.lock")).unwrap(),
                before_nfu,
                "{label} {cmd:?} mutated nfu.lock"
            );
        }
    }
}
