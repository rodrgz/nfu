use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::harness::{
    TestHarness, failure, json_success, reject_non_regular_files, rewrite_config, success,
};

#[test]
fn sigint_and_sigterm_cleanup_the_isolated_worktree() {
    for signal in ["-INT", "-TERM"] {
        let h = TestHarness::new("interrupt");
        h.set_state("block-update", "1");
        let mut child = h
            .nfu_command(&["update", "--dry-run", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let marker = h.state_dir.join("active-worktree");
        let start = Instant::now();
        let worktree = loop {
            if let Ok(path) = fs::read_to_string(&marker)
                && !path.trim().is_empty()
            {
                break PathBuf::from(path.trim());
            }
            if start.elapsed() > Duration::from_secs(10) || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!(
                    "isolated worktree was not created: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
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
                panic!("nfu did not exit after {signal}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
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
fn status_rejects_non_regular_configuration_and_locks() {
    reject_non_regular_files(
        &["status", "--json"],
        &["nfu.toml", "flake.lock", "nfu.lock", "locks/nfu.lock"],
    );
}

#[test]
fn configured_lock_in_a_directory_can_be_read_and_mirrored() {
    let h = TestHarness::new("nested-regular-lock");
    fs::create_dir(h.repo_dir.join("locks")).unwrap();
    fs::rename(
        h.repo_dir.join("nfu.lock"),
        h.repo_dir.join("locks/nfu.lock"),
    )
    .unwrap();
    rewrite_config(&h, |raw| raw.replace("nfu.lock", "locks/nfu.lock"));
    assert_eq!(
        json_success(h.run_nfu(&["status", "--json"]))["lockPresent"],
        true
    );
    h.git(&["add", "locks/nfu.lock"]);
    json_success(h.run_nfu(&["build", "--json"]));
}

#[test]
fn lock_paths_must_stay_inside_the_checkout() {
    let h = TestHarness::new("lock-path");
    let external = h.root.join("outside.lock");
    let original = h.read_nfu_lock();
    fs::write(&external, &original).unwrap();
    let toml = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&toml).unwrap();
    std::os::unix::fs::symlink(&h.root, h.repo_dir.join("outside")).unwrap();
    for path in [
        external.to_str().unwrap(),
        "../outside.lock",
        "./flake.lock",
        ".git/config",
        "outside/outside.lock",
    ] {
        fs::write(&toml, config.replace("nfu.lock", path)).unwrap();
        let out = h.run_nfu(&["build", "--json"]);
        assert_eq!(out.status.code(), Some(1), "{path}");
        assert!(out.stdout.is_empty());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("lock_file") || error.contains("symbolic link"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&external).unwrap(), original);
    }
    fs::write(&toml, config.replace("nfu.lock", "./locks/nfu.lock")).unwrap();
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
fn worktree_git_diff_failure_aborts_leaving_locks_untouched() {
    let h = TestHarness::new("git-diff-fail");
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
            stderr.contains("git diff") && stderr.contains("failed"),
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
            r#"{"version":1,"overrides":{},"extra":true}"#,
            "unexpected field 'extra'",
        ),
        (
            "unknown-inactive-target",
            r#"{"version":1,"overrides":{},"targets":{"host":{"overrides":{}},"inactive":{"overrides":{},"extra":null}}}"#,
            "unexpected field 'targets.inactive.extra'",
        ),
        (
            "float-version",
            r#"{"version":1.0,"overrides":{}}"#,
            "version",
        ),
        (
            "unknown-locked-field",
            r#"{"version":1,"overrides":{"qutebrowser":{"source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","narHash":"sha256-test=","lastModified":1700000000}}}}"#,
            "unexpected field 'overrides.qutebrowser.locked.lastModified'",
        ),
        (
            "rewrite-triggering-unknown-override-field",
            r#"{"version":1,"overrides":{"qutebrowser":{"source":"input","input":"nixpkgs-stable","extra":"drop-me"}}}"#,
            "unexpected field 'overrides.qutebrowser.extra'",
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
            let stderr = failure(h.run_nfu(&cmd), 1);
            assert!(
                stderr.contains(expected_err),
                "{label} {cmd:?}: expected '{expected_err}' in '{stderr}'"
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
