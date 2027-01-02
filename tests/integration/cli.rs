use std::fs;

use super::harness::{TestHarness, set_in_entry, success};

#[test]
fn diagnostics_identify_the_file_and_missing_lock() {
    let h = TestHarness::new("diagnostics");
    let flake = h.repo_dir.join("flake.nix");
    let original = fs::read_to_string(&flake).unwrap();
    set_in_entry(&h, "packages/modde", "auto".into());
    let out = h.run_nfu(&["status", "--json"]);
    let message = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        message.contains("unknown key nfu.targets.host.packages.modde"),
        "{message}"
    );
    fs::write(&flake, original).unwrap();
    fs::write(h.repo_dir.join("nfu.lock"), "{").unwrap();
    let out = h.run_nfu(&["status", "--json"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("nfu.lock"));
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["lockPresent"], false);
}

#[test]
fn cli_lists_new_workflow_and_rejects_old_commands() {
    let h = TestHarness::new("cli-help");
    for (args, hint) in [
        (vec![], "Environment:"),
        (vec!["-h"], "FLAKE"),
        (vec!["--help"], "-v, --verbose"),
        (vec!["rollback", "--help"], "Discards"),
        (vec!["update", "--help"], "repeatable"),
    ] {
        let out = h.run_nfu(&args);
        assert!(out.status.success(), "{args:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(hint), "expected {hint:?} in:\n{stdout}");
    }
    let short_help = String::from_utf8_lossy(&h.run_nfu(&[]).stdout).into_owned();
    assert!(!short_help.contains("Exit codes:"), "{short_help}");

    let long_help = success(h.run_nfu(&["--help"]));
    assert!(!long_help.contains("Exit codes"), "{long_help}");
    assert!(
        long_help
            .lines()
            .any(|line| line.trim_start().starts_with("build "))
    );
    for command in ["plan", "retry"] {
        let out = h.run_nfu(&[command]);
        assert_eq!(out.status.code(), Some(2), "{command}");
        assert!(out.stdout.is_empty());
    }
    for removed in [
        vec!["update", "--no-commit"],
        vec!["build", "--no-commit"],
        vec!["status", "--bogus"],
        vec!["rollback", "--to-validated"],
        vec!["rollback", "--no-commit"],
    ] {
        let out = h.run_nfu(&removed);
        assert_eq!(out.status.code(), Some(2), "{removed:?}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn the_library_leaves_the_signal_handlers_of_its_caller() {
    let handlers = || {
        [libc::SIGINT, libc::SIGTERM, libc::SIGHUP].map(|signal| {
            // SAFETY: a zeroed sigaction is valid, and a null action only reads
            // the current one into it.
            unsafe {
                let mut current: libc::sigaction = std::mem::zeroed();
                assert_eq!(
                    libc::sigaction(signal, std::ptr::null(), &raw mut current),
                    0
                );
                current.sa_sigaction
            }
        })
    };
    let before = handlers();
    nfu::cli::run(["status", "--no-such-option"]).unwrap_err();
    assert_eq!(handlers(), before);
}

#[cfg(target_os = "linux")]
#[test]
fn an_argument_that_is_not_unicode_is_taken_or_refused() {
    use std::os::unix::ffi::OsStrExt as _;

    let h = TestHarness::new("argument-bytes");
    let link = h.root.join(std::ffi::OsStr::from_bytes(b"result-\xff"));
    let mut command = h.nfu_command(&["build", "--out-link"]);
    let out = command.arg(&link).output().unwrap();
    assert_ne!(
        out.status.code(),
        Some(101),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = h
        .nfu_command(&["status", "--target"])
        .arg(link.file_name().unwrap())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}
