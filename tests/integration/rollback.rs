use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;

use super::harness::{
    TestHarness, json_success, make_flake_lock, nix_calls, reject_non_regular_files,
    rewrite_output, run_failure, stable_override_bytes, success, write_stable_override,
};

/// Commits an empty `nfu.lock` padded far past the limit of
/// `rollback_with_file_size_limit`.
fn commit_oversized_nfu_lock(h: &TestHarness) {
    let padded = format!(
        "{{\n  \"targets\": {{}},\n  \"version\": 1\n}}{}\n",
        " ".repeat(256 * 1024)
    );
    fs::write(h.repo_dir.join("nfu.lock"), padded).unwrap();
    h.git(&["commit", "-am", "test: oversized override lock"]);
}

/// Runs `nfu rollback` so that it can write `flake.lock` but not the padded
/// `nfu.lock`: `ulimit -f` allows 32 or 64 KiB, depending on the shell, and an
/// ignored `SIGXFSZ` turns a larger write into an error.
fn rollback_with_file_size_limit(h: &TestHarness) -> Output {
    h.command("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 64; exec \"$0\" rollback"])
        .arg(env!("CARGO_BIN_EXE_nfu"))
        .output()
        .expect("run nfu")
}

#[test]
fn rollback_input_restores_shared_pins_and_discards_preview_offline() {
    let h = TestHarness::new("rollback-shared");
    rewrite_output(&h, |output| {
        output["targets"]["other"] = serde_json::json!({"attr": "nixosConfigurations.other"});
    });
    let pin = include_str!("../fixtures/lock-v1/valid/release-target.json");
    fs::write(h.repo_dir.join("nfu.lock"), pin).unwrap();
    h.git(&["commit", "-am", "test: pin release"]);
    fs::write(h.repo_dir.join("nfu.lock"), r#"{"version":1,"targets":{}}"#).unwrap();
    fs::write(
        h.repo_dir.join("flake.lock"),
        make_flake_lock("rev-init", "sha256-init=", "other-new"),
    )
    .unwrap();
    let preview = h.repo_dir.join(".git/nfu/preview.json");
    fs::create_dir_all(preview.parent().unwrap()).unwrap();
    fs::write(&preview, "expired").unwrap();
    // The pin was chosen against nixpkgs, so rolling nixpkgs back restores it.
    success(h.run_nfu(&["rollback", "--input", "nixpkgs"]));
    assert_eq!(h.read_nfu_lock(), pin);
    assert!(!preview.exists());
    assert!(nix_calls(&h).is_empty());
}

#[test]
fn rollback_handles_uncommitted_and_committed_locks_without_committing() {
    let h = TestHarness::new("rollback");
    let head0 = h.git(&["rev-parse", "HEAD"]).trim().to_string();

    // Seed initial primary approval so subsequent update can resolve last-known-good.
    success(h.run_nfu(&["build"]));

    // 1. Update writes locks to working tree (no commit) and records history.
    h.set_next_flake_lock("rev-NC", "sha256-hash-NC=", "other-NC");
    h.set_state("rule-rev-NC:primary", "cache-miss");
    let out_u1 = h.run_nfu(&["update"]);
    assert!(
        out_u1.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&out_u1.stderr)
    );
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head0);
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-NC\""));
    assert!(h.read_nfu_lock().contains("last-known-good"));
    // Rollback uncommitted changes restores both files together from HEAD.
    let out_rb_u = h.run_nfu(&["rollback"]);
    assert!(out_rb_u.status.success());
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-init\""));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head0);

    // 2. User commits locks with any message (even mixed with other files) ->
    // the pin was chosen against nixpkgs, so rolling back another input keeps it.
    let out_u2 = h.run_nfu(&["update"]);
    assert!(out_u2.status.success());
    fs::write(h.repo_dir.join("notes.txt"), "mixed commit\n").unwrap();
    h.git(&["add", "-A"]);
    h.git(&["commit", "-m", "feat: custom user commit with locks"]);
    let head1 = h.git(&["rev-parse", "HEAD"]).trim().to_string();
    let pinned = h.read_nfu_lock();

    let out_rb_one = h.run_nfu(&["rollback", "--input", "other"]);
    assert!(
        out_rb_one.status.success(),
        "rollback --input other failed: {}",
        String::from_utf8_lossy(&out_rb_one.stderr)
    );
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head1);
    let lock_after_one = h.read_flake_lock();
    assert!(lock_after_one.contains("\"rev\": \"rev-NC\""));
    assert!(lock_after_one.contains("\"rev\": \"other-init\""));
    assert!(lock_after_one.contains("\"rev\": \"child-other-init\""));
    assert_eq!(h.read_nfu_lock(), pinned);
    h.git(&["commit", "-am", "chore: keep partial rollback"]);

    // 3. After another lock update + a later unrelated commit, rollback finds the last
    // lock-modifying commit and restores both locks to its parent in the working tree.
    h.set_next_flake_lock("rev-R2", "sha256-hash-R2=", "other-R2");
    let out_r2 = h.run_nfu(&["update"]);
    assert!(out_r2.status.success());
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    h.git(&["commit", "-am", "chore: bump to rev-R2"]);
    fs::write(h.repo_dir.join("notes.txt"), "later unrelated edit\n").unwrap();
    h.git(&["commit", "-am", "docs: unrelated commit after lock update"]);
    let head3 = h.git(&["rev-parse", "HEAD"]).trim().to_string();

    let out_rb_all = h.run_nfu(&["rollback", "--json"]);
    assert!(
        out_rb_all.status.success(),
        "{}",
        String::from_utf8_lossy(&out_rb_all.stderr)
    );
    let rb_json: serde_json::Value = serde_json::from_slice(&out_rb_all.stdout).unwrap();
    assert_eq!(rb_json["mode"], "previous-lock");
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), head3);
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-NC\""));
    assert_eq!(h.read_nfu_lock(), pinned);
    assert!(!h.has_any_nfu_ref());
}

#[test]
fn rollback_restores_flake_lock_when_nfu_lock_write_fails() {
    let h = TestHarness::new("rollback-restore");
    commit_oversized_nfu_lock(&h);

    // Seed initial primary approval so update can fall back to last-known-good.
    success(h.run_nfu(&["build"]));

    h.set_next_flake_lock("rev-RB", "sha256-hash-RB=", "other-RB");
    h.set_state("rule-rev-RB:primary", "cache-miss");
    let out_upd = h.run_nfu(&["update"]);
    assert!(
        out_upd.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&out_upd.stderr)
    );

    let pre_flake = h.read_flake_lock();
    let pre_nfu = h.read_nfu_lock();
    let pre_head = h.git(&["rev-parse", "HEAD"]).trim().to_string();
    assert!(pre_flake.contains("\"rev\": \"rev-RB\""));
    assert!(pre_nfu.contains("last-known-good"));

    let out_rb = rollback_with_file_size_limit(&h);
    assert!(
        !out_rb.status.success(),
        "rollback should fail when nfu.lock cannot be written"
    );
    let stderr = String::from_utf8_lossy(&out_rb.stderr);
    assert!(stderr.contains("File too large"), "{stderr}");

    assert_eq!(h.read_flake_lock(), pre_flake);
    assert_eq!(h.read_nfu_lock(), pre_nfu);
    assert_eq!(h.git(&["rev-parse", "HEAD"]).trim(), pre_head);
    assert!(!h.has_any_nfu_ref());
}

#[test]
fn rollback_input_resolves_node_key_collision_preserving_sibling_inputs() {
    let h = TestHarness::new("rollback-collision");
    let baseline = r#"{
  "nodes": {
    "common": {
      "locked": {
        "narHash": "sha256-common-old=",
        "owner": "example",
        "repo": "common",
        "rev": "common-old",
        "type": "github"
      }
    },
    "nixpkgs": {
      "locked": {
        "narHash": "sha256-nixpkgs=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "nixpkgs-rev",
        "type": "github"
      }
    },
    "nixpkgs-stable": {
      "locked": {
        "narHash": "sha256-stable=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "stable-rev",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs",
        "nixpkgs-stable": "nixpkgs-stable",
        "z": "common"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
    let current = r#"{
  "nodes": {
    "a": {
      "inputs": {
        "common": "common"
      },
      "locked": {
        "narHash": "sha256-a=",
        "owner": "example",
        "repo": "a",
        "rev": "a-rev",
        "type": "github"
      }
    },
    "common": {
      "locked": {
        "narHash": "sha256-common-distinct=",
        "owner": "example",
        "repo": "common",
        "rev": "common-distinct",
        "type": "github"
      }
    },
    "common_2": {
      "locked": {
        "narHash": "sha256-common-new=",
        "owner": "example",
        "repo": "common",
        "rev": "common-new",
        "type": "github"
      }
    },
    "nixpkgs": {
      "locked": {
        "narHash": "sha256-nixpkgs=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "nixpkgs-rev",
        "type": "github"
      }
    },
    "nixpkgs-stable": {
      "locked": {
        "narHash": "sha256-stable=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "stable-rev",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "a": "a",
        "nixpkgs": "nixpkgs",
        "nixpkgs-stable": "nixpkgs-stable",
        "z": "common_2"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
    fs::write(h.repo_dir.join("flake.lock"), baseline).unwrap();
    h.git(&["commit", "-am", "chore: baseline lock with z -> common"]);
    fs::write(h.repo_dir.join("flake.lock"), current).unwrap();
    h.git(&[
        "commit",
        "-am",
        "chore: add a -> common and update z -> common_2",
    ]);

    let out = h.run_nfu(&["rollback", "--input", "z", "--json"]);
    assert!(
        out.status.success(),
        "rollback --input z failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_str(&h.read_flake_lock()).unwrap();
    assert_eq!(parsed["nodes"]["root"]["inputs"]["a"], "a");
    assert_eq!(parsed["nodes"]["a"]["inputs"]["common"], "common");
    assert_eq!(
        parsed["nodes"]["common"]["locked"]["rev"],
        "common-distinct"
    );
    let z_node = parsed["nodes"]["root"]["inputs"]["z"].as_str().unwrap();
    assert_ne!(z_node, "common");
    assert_eq!(parsed["nodes"][z_node]["locked"]["rev"], "common-old");
}

#[test]
fn rollback_input_aborts_on_broken_follows_leaving_locks_unchanged() {
    let h = TestHarness::new("rollback-broken-follows");
    let baseline = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "narHash": "sha256-nixpkgs=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "nixpkgs-rev",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs",
        "z": "z"
      }
    },
    "z": {
      "inputs": {
        "broken": ["removed_root"]
      },
      "locked": {
        "narHash": "sha256-z-old=",
        "owner": "example",
        "repo": "z",
        "rev": "z-old",
        "type": "github"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
    let current = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "narHash": "sha256-nixpkgs=",
        "owner": "nixos",
        "repo": "nixpkgs",
        "rev": "nixpkgs-rev",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs",
        "z": "z"
      }
    },
    "z": {
      "locked": {
        "narHash": "sha256-z-new=",
        "owner": "example",
        "repo": "z",
        "rev": "z-new",
        "type": "github"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
    fs::write(h.repo_dir.join("flake.lock"), baseline).unwrap();
    h.git(&["commit", "-am", "chore: baseline with follows"]);
    fs::write(h.repo_dir.join("flake.lock"), current).unwrap();
    h.git(&["commit", "-am", "chore: current without broken follows"]);

    let pre_flake = fs::read(h.repo_dir.join("flake.lock")).unwrap();
    let pre_nfu = fs::read(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["rollback", "--input", "z", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("broken follows"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(h.repo_dir.join("flake.lock")).unwrap(), pre_flake);
    assert_eq!(fs::read(h.repo_dir.join("nfu.lock")).unwrap(), pre_nfu);
}

#[test]
fn rollback_handles_mm_index_state_without_modifying_index() {
    let h = TestHarness::new("rollback-mm");
    let rev1 = make_flake_lock("rev-1", "sha256-1=", "other-1");
    let rev2 = make_flake_lock("rev-2", "sha256-2=", "other-2");
    let rev3 = make_flake_lock("rev-3", "sha256-3=", "other-3");

    fs::write(h.repo_dir.join("flake.lock"), &rev1).unwrap();
    h.git(&["commit", "-am", "chore: lock rev 1"]);
    fs::write(h.repo_dir.join("flake.lock"), &rev2).unwrap();
    h.git(&["commit", "-am", "chore: lock rev 2"]);

    // Enter MM state: HEAD = rev2, index = rev3, disk = rev2.
    fs::write(h.repo_dir.join("flake.lock"), &rev3).unwrap();
    h.git(&["add", "flake.lock"]);
    fs::write(h.repo_dir.join("flake.lock"), &rev2).unwrap();
    assert!(
        h.git(&["status", "--short", "flake.lock"])
            .starts_with("MM ")
    );

    // 1. MM alone: selects HEAD (rev2), keeps disk at rev2 and index at rev3, returns noop.
    let out_noop = h.run_nfu(&["rollback", "--json"]);
    assert!(
        out_noop.status.success(),
        "{}",
        String::from_utf8_lossy(&out_noop.stderr)
    );
    let report_noop: serde_json::Value = serde_json::from_slice(&out_noop.stdout).unwrap();
    assert_eq!(report_noop["mode"], "noop");
    assert_eq!(h.read_flake_lock(), rev2);
    assert_eq!(h.git(&["show", ":flake.lock"]), rev3);

    // 2. MM on flake.lock + unstaged edit on nfu.lock -> restores nfu.lock to HEAD, keeps index at rev3.
    let head_nfu = h.read_nfu_lock();
    fs::write(
        h.repo_dir.join("nfu.lock"),
        "{\"targets\":{},\"version\":1}\n",
    )
    .unwrap();
    let out_uncommitted = h.run_nfu(&["rollback", "--json"]);
    assert!(out_uncommitted.status.success());
    let report_uncommitted: serde_json::Value =
        serde_json::from_slice(&out_uncommitted.stdout).unwrap();
    assert_eq!(report_uncommitted["mode"], "uncommitted");
    assert_eq!(h.read_nfu_lock(), head_nfu);
    assert_eq!(h.read_flake_lock(), rev2);
    assert_eq!(h.git(&["show", ":flake.lock"]), rev3);

    // 3. Clean HEAD == index == disk -> previous-lock (rev1).
    h.git(&["checkout", "HEAD", "--", "flake.lock"]);
    assert!(h.git(&["status", "--short"]).trim().is_empty());
    let out_prev = h.run_nfu(&["rollback", "--json"]);
    assert!(out_prev.status.success());
    let report_prev: serde_json::Value = serde_json::from_slice(&out_prev.stdout).unwrap();
    assert_eq!(report_prev["mode"], "previous-lock");
    assert_eq!(h.read_flake_lock(), rev1);
}

#[test]
fn rollback_all_removes_recreated_flake_lock_when_nfu_write_fails() {
    let h = TestHarness::new("rollback-absent-flake-lock");
    commit_oversized_nfu_lock(&h);

    // Delete flake.lock and dirty nfu.lock -> rollback recreates flake.lock, fails
    // writing nfu.lock, and must unlink the recreated flake.lock!
    fs::remove_file(h.repo_dir.join("flake.lock")).unwrap();
    write_stable_override(&h, "qutebrowser");

    let out = rollback_with_file_size_limit(&h);
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("File too large"), "{stderr}");
    assert!(
        !h.repo_dir.join("flake.lock").exists(),
        "recreated flake.lock must be removed when second write fails"
    );
}

#[test]
fn rollback_preserves_locks_when_git_show_fails_and_handles_historically_missing_nfu_lock() {
    let h = TestHarness::new("rollback-git-show-error");
    let committed_nfu = format!("{}\n", stable_override_bytes("qutebrowser"));
    fs::write(h.repo_dir.join("nfu.lock"), &committed_nfu).unwrap();
    h.git(&["add", "nfu.lock"]);
    h.git(&["commit", "-m", "chore: commit override"]);

    let dirty_flake = make_flake_lock("rev-dirty", "sha256-dirty=", "other-dirty");
    let dirty_nfu = format!("{}\n", stable_override_bytes("hello"));
    fs::write(h.repo_dir.join("flake.lock"), &dirty_flake).unwrap();
    fs::write(h.repo_dir.join("nfu.lock"), &dirty_nfu).unwrap();

    // Inject exit 128 only on `git show HEAD:nfu.lock`.
    let git_wrapper = h.bin_dir.join("git");
    fs::write(
        &git_wrapper,
        "#!/bin/sh\nif [ \"${1:-}\" = show ] && [ \"${2:-}\" = HEAD:nfu.lock ]; then\n  echo \"fatal: simulated git show failure\" >&2\n  exit 128\nfi\nPATH=\"${PATH#*:}\"\nexec git \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&git_wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let failed = h.run_nfu(&["rollback", "--json"]);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(h.read_flake_lock(), dirty_flake);
    assert_eq!(h.read_nfu_lock(), dirty_nfu);

    // Without the injected failure, rollback restores the committed override.
    fs::remove_file(&git_wrapper).unwrap();
    let recovered = json_success(h.run_nfu(&["rollback", "--json"]));
    assert_eq!(recovered["mode"], "uncommitted");
    assert_eq!(h.read_nfu_lock(), committed_nfu);

    // Rolling back to a commit that genuinely pre-dated nfu.lock writes an empty lock.
    let h_missing = TestHarness::new("rollback-missing-nfu-lock");
    h_missing.git(&["rm", "nfu.lock"]);
    h_missing.git(&["commit", "-m", "chore: pre-nfu commit without nfu.lock"]);
    fs::write(
        h_missing.repo_dir.join("flake.lock"),
        make_flake_lock("rev-after", "sha256-after=", "other-after"),
    )
    .unwrap();
    fs::write(h_missing.repo_dir.join("nfu.lock"), &committed_nfu).unwrap();
    h_missing.git(&["add", "flake.lock", "nfu.lock"]);
    h_missing.git(&["commit", "-m", "chore: add nfu.lock"]);

    let rb_missing = json_success(h_missing.run_nfu(&["rollback", "--json"]));
    assert_eq!(rb_missing["mode"], "previous-lock");
    assert_eq!(
        h_missing.read_nfu_lock(),
        "{\n  \"targets\": {},\n  \"version\": 1\n}\n"
    );
}

#[test]
fn rollback_refuses_an_unreadable_lock_and_its_way_out_works() {
    let h = TestHarness::new("rollback-unreadable");
    let old_nfu = "{\"targets\":{},\"version\":2}\n";
    fs::write(h.repo_dir.join("nfu.lock"), old_nfu).unwrap();
    h.git(&["commit", "-am", "chore: a lock of another version"]);
    let old_flake = h.read_flake_lock();

    let new_flake = make_flake_lock("rev-new", "sha256-new=", "other-new");
    fs::write(h.repo_dir.join("flake.lock"), &new_flake).unwrap();
    let new_nfu = "{\n  \"targets\": {},\n  \"version\": 1\n}\n";
    fs::write(h.repo_dir.join("nfu.lock"), new_nfu).unwrap();
    h.git(&["commit", "-am", "chore: update pins and lock"]);

    let stderr = run_failure(&h, &["rollback"], 1);
    assert!(
        stderr.contains("nfu.lock at") && stderr.contains("unsupported version 2"),
        "{stderr}"
    );
    assert_eq!(h.read_flake_lock(), new_flake);
    assert_eq!(h.read_nfu_lock(), new_nfu);

    // Run the printed command as it is.
    let printed = stderr
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("git restore"))
        .unwrap_or_else(|| panic!("no command in {stderr}"));
    let nfu_dir = std::path::Path::new(env!("CARGO_BIN_EXE_nfu"))
        .parent()
        .unwrap();
    let path = format!(
        "{}:{}:{}",
        h.bin_dir.display(),
        nfu_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    success(
        h.command("sh")
            .env("PATH", path)
            .args(["-c", printed])
            .output()
            .unwrap(),
    );
    assert_eq!(h.read_flake_lock(), old_flake);
    assert_eq!(h.read_nfu_lock(), new_nfu);
}

#[test]
fn rollback_input_does_not_ignore_an_unreadable_baseline_lock() {
    let h = TestHarness::new("rollback-input-unreadable");
    let old_nfu = "{\"targets\":{},\"version\":2}\n";
    fs::write(h.repo_dir.join("nfu.lock"), old_nfu).unwrap();
    h.git(&["commit", "-am", "chore: a lock of another version"]);
    let new_flake = make_flake_lock("rev-init", "sha256-init=", "other-new");
    fs::write(h.repo_dir.join("flake.lock"), &new_flake).unwrap();
    let new_nfu = "{\n  \"targets\": {},\n  \"version\": 1\n}\n";
    fs::write(h.repo_dir.join("nfu.lock"), new_nfu).unwrap();
    h.git(&["commit", "-am", "chore: update pins and lock"]);

    // Nothing tells whether that lock had overrides that depend on `other`.
    let stderr = run_failure(&h, &["rollback", "--input", "other"], 1);
    assert!(
        stderr.contains("can't be read by this version of nfu"),
        "{stderr}"
    );
    assert_eq!(h.read_flake_lock(), new_flake);
    assert_eq!(h.read_nfu_lock(), new_nfu);
}

/// A release override chosen against `nixpkgs`, together with the pins of
/// `nixpkgs` and `other` that were new at the time.
fn lock_release_override(h: &TestHarness) -> &'static str {
    let pin = include_str!("../fixtures/lock-v1/valid/release-target.json");
    fs::write(h.repo_dir.join("nfu.lock"), pin).unwrap();
    let flake = make_flake_lock("rev-new", "sha256-new=", "other-new");
    fs::write(h.repo_dir.join("flake.lock"), flake).unwrap();
    pin
}

#[test]
fn rollback_input_keeps_overrides_that_do_not_depend_on_the_input() {
    for committed in [false, true] {
        let h = TestHarness::new("rollback-unrelated-input");
        let pin = lock_release_override(&h);
        if committed {
            h.git(&["commit", "-am", "test: update with a release override"]);
        }

        success(h.run_nfu(&["rollback", "--input", "other"]));
        assert_eq!(input_revs(&h), (true, false), "committed: {committed}");
        assert!(h.read_flake_lock().contains("rev-new"));
        assert_eq!(h.read_nfu_lock(), pin, "committed: {committed}");
    }

    // The override was chosen against nixpkgs, so it goes back with it.
    let h = TestHarness::new("rollback-primary-input");
    lock_release_override(&h);
    success(h.run_nfu(&["rollback", "--input", "nixpkgs"]));
    assert!(h.read_flake_lock().contains("rev-init"));
    assert!(h.read_flake_lock().contains("other-new"));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
}

#[test]
fn rollback_needs_neither_configuration_nor_nix() {
    let args: [&[&str]; 2] = [&["rollback"], &["rollback", "--input", "nixpkgs"]];
    // Neither the flake nor a leftover nfu.toml matters.
    for flake in ["{ this is not Nix", "{ outputs = _: {}; }\n"] {
        for args in args {
            let h = TestHarness::new("rollback-no-config");
            let old_flake = h.read_flake_lock();
            let old_nfu = h.read_nfu_lock();
            lock_release_override(&h);
            h.git(&["commit", "-am", "test: update with a release override"]);
            fs::write(h.repo_dir.join("nfu.toml"), "not = [valid toml").unwrap();
            fs::write(h.repo_dir.join("flake.nix"), flake).unwrap();

            success(h.run_nfu(args));
            assert_eq!(h.read_nfu_lock(), old_nfu, "{flake:?} {args:?}");
            // `--input` leaves the other inputs as they are.
            if args.len() == 1 {
                assert_eq!(h.read_flake_lock(), old_flake, "{flake:?}");
            } else {
                assert!(h.read_flake_lock().contains("rev-init"));
                assert!(h.read_flake_lock().contains("other-new"));
            }
            assert_eq!(nix_calls(&h), Vec::<String>::new(), "{flake:?} {args:?}");
        }
    }
}

#[test]
fn rollback_rejects_non_regular_locks() {
    reject_non_regular_files(&["rollback", "--json"], &["flake.lock", "nfu.lock"]);
}

fn input_revs(h: &TestHarness) -> (bool, bool) {
    let lock = h.read_flake_lock();
    (
        lock.contains("\"rev\": \"other-init\""),
        lock.contains("\"rev\": \"rev-init\""),
    )
}

#[test]
fn rollback_of_an_input_that_only_follows_names_the_followed_ones() {
    let h = TestHarness::new("rollback-follows");
    for rev in ["rev-init", "rev-new"] {
        let mut lock: serde_json::Value =
            serde_json::from_str(&make_flake_lock(rev, "sha256-pin=", "other-init")).unwrap();
        let other = lock["nodes"]["root"]["inputs"]["other"]
            .as_str()
            .unwrap()
            .to_owned();
        lock["nodes"][&other]["inputs"] = serde_json::json!({"pkgs": ["nixpkgs"]});
        fs::write(h.repo_dir.join("flake.lock"), lock.to_string()).unwrap();
        h.git(&["commit", "-am", "test: bump nixpkgs"]);
    }
    // Only the first commit, which added the `follows`, changed `other`.
    success(h.run_nfu(&["rollback", "--input", "other"]));
    h.git(&["checkout", "--", "flake.lock"]);
    h.git(&["checkout", "--orphan", "fresh"]);
    h.git(&["commit", "-m", "test: start over"]);
    let lock = h.read_flake_lock().replace("rev-new", "rev-newer");
    fs::write(h.repo_dir.join("flake.lock"), &lock).unwrap();
    h.git(&["commit", "-am", "test: bump nixpkgs again"]);

    let stderr = run_failure(&h, &["rollback", "--input", "other"], 1);

    assert!(
        stderr.contains("no commit in Git history changed")
            && stderr.contains("It follows 'nixpkgs'")
            && stderr.contains("nfu rollback without --input"),
        "{stderr}"
    );
    assert_eq!(h.read_flake_lock(), lock);
}

#[test]
fn rollback_input_goes_to_the_last_commit_that_changed_that_input() {
    let h = TestHarness::new("rollback-input-history");
    let commit = |nixpkgs: &str, other: &str, subject: &str| {
        let lock = make_flake_lock(nixpkgs, "sha256-pin=", other);
        fs::write(h.repo_dir.join("flake.lock"), lock).unwrap();
        h.git(&["commit", "-am", subject]);
        h.git(&["rev-parse", "HEAD"])[..12].to_string()
    };
    let changed_other = commit("rev-init", "other-new", "test: bump other");
    commit("rev-new", "other-new", "test: bump nixpkgs");

    // The last commit that touched flake.lock left `other` alone.
    let message = success(h.run_nfu(&["rollback", "--input", "other"]));
    assert!(
        message.contains(&changed_other[..7]) && message.contains("input 'other'"),
        "{message}"
    );
    assert_eq!(input_revs(&h), (true, false));
    h.git(&["checkout", "--", "flake.lock"]);

    // An uncommitted change of another input stays.
    let pending = make_flake_lock("rev-pending", "sha256-pin=", "other-new");
    fs::write(h.repo_dir.join("flake.lock"), pending).unwrap();
    success(h.run_nfu(&["rollback", "--input", "other"]));
    assert_eq!(input_revs(&h), (true, false));
    assert!(h.read_flake_lock().contains("rev-pending"));
    h.git(&["checkout", "--", "flake.lock"]);

    let before = h.read_flake_lock();
    let stderr = run_failure(&h, &["rollback", "--input", "nixpkgs-stable"], 1);
    assert!(
        stderr.contains("no commit in Git history changed"),
        "{stderr}"
    );
    assert!(!stderr.contains("It follows"), "{stderr}");
    let stderr = run_failure(&h, &["rollback", "--input", "typo"], 1);
    assert!(
        stderr.contains("input 'typo' not found in flake.lock"),
        "{stderr}"
    );
    assert_eq!(h.read_flake_lock(), before);
}
