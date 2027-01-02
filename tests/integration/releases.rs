use std::fs;
use std::os::unix::fs::PermissionsExt;

use serde_json::json;

use super::harness::{
    TestHarness, archive_fixture, history_path, make_flake_lock, nix_calls, rewrite_config, success,
};

#[test]
fn archive_requires_remote_dependencies_and_validates_before_reusing_a_pin() {
    let h = archive_fixture();
    let before = h.read_flake_lock();
    let preview = h.run_nfu(&["update", "--dry-run", "-v"]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert_eq!(before, h.read_flake_lock());
    assert!(!h.has_any_nfu_ref());
    let diagnostics = String::from_utf8_lossy(&preview.stderr);
    assert!(
        diagnostics.contains("python3.14-pykeepass"),
        "{diagnostics}"
    );
    let queries = fs::read_to_string(h.state_dir.join("queries")).unwrap();
    assert_eq!(queries.lines().count(), 2);
    let limits = "--option connect-timeout 15 --option stalled-download-timeout 60";
    assert!(queries.lines().all(|line| line.contains(limits)));
    let calls = nix_calls(&h);
    assert!(
        calls
            .iter()
            .any(|line| line.starts_with("flake metadata") && line.contains(limits))
    );
    assert!(calls.iter().all(|line| !line.contains(limits)
        || line.starts_with("flake metadata")
        || line.starts_with("path-info")));
    assert!(queries.lines().next().unwrap().contains("bbbbbbbbbbbb"));
    let update = h.run_nfu(&["update"]);
    assert!(
        update.status.success(),
        "{}",
        String::from_utf8_lossy(&update.stderr)
    );
    success(h.run_nfu(&["build", "--json"]));
    let lock = h.read_nfu_lock();
    assert!(
        lock.contains(r#""source": "release""#) && lock.contains(&"c".repeat(40)),
        "{lock}"
    );
    let path = h.repo_dir.join("nfu.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace(r#""cache:https://cache.nixos.org", "#, ""),
    )
    .unwrap();
    h.git(&["commit", "-am", "test: only local history"]);
    h.set_next_flake_lock("rev-D", "sha256-d=", "other-D");
    h.set_state("rule-rev-D:primary", "cache-miss");
    let later = h.run_nfu(&["update"]);
    assert!(
        later.status.success(),
        "{}",
        String::from_utf8_lossy(&later.stderr)
    );
    let reused = h.read_nfu_lock();
    assert!(
        reused.contains("last-known-good") && reused.contains(&"c".repeat(40)),
        "{reused}"
    );
}

#[test]
fn default_order_skips_the_cache_step_without_an_official_channel() {
    for (name, owner, branch, skipped) in [
        (
            "no-ref",
            "NixOS",
            None,
            "missing original channel reference",
        ),
        (
            "fork",
            "someone",
            Some("nixos-unstable"),
            "unsupported source",
        ),
        (
            "branch",
            "NixOS",
            Some("master"),
            "unsupported or ambiguous channel",
        ),
    ] {
        let h = TestHarness::new(name);
        let curl = h.bin_dir.join("curl");
        let queried = h.state_dir.join("unexpected-archive");
        fs::write(
            &curl,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", queried.display()),
        )
        .unwrap();
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
        let next_lock = |rev: &str| {
            let mut lock: serde_json::Value =
                serde_json::from_str(&make_flake_lock(rev, "sha256-next=", "other-next")).unwrap();
            let node = &mut lock["nodes"]["nixpkgs_3"];
            node["locked"]["owner"] = json!(owner);
            node["original"] = json!({"type": "github", "owner": owner, "repo": "nixpkgs"});
            if let Some(branch) = branch {
                node["original"]["ref"] = json!(branch);
            }
            h.set_state(
                "next-flake.lock",
                &serde_json::to_string_pretty(&lock).unwrap(),
            );
        };

        next_lock("rev-A");
        success(h.run_nfu(&["update"]));
        success(h.run_nfu(&["build", "--json"]));
        next_lock("rev-B");
        h.set_state("rule-rev-B:primary", "cache-miss");
        let out = h.run_nfu(&["update", "-v"]);
        let diagnostics = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{name}: {diagnostics}");

        assert!(
            diagnostics.contains("cache:https://cache.nixos.org")
                && diagnostics.contains(skipped)
                && diagnostics.contains("exhausted 0 earlier releases"),
            "{name}: {diagnostics}"
        );
        let lock = h.read_nfu_lock();
        assert!(
            lock.contains("last-known-good") && lock.contains("rev-A"),
            "{name}: {lock}"
        );
        assert!(!queried.exists(), "{name}");
    }
}

#[test]
fn a_release_that_one_cache_misses_is_looked_up_in_the_next() {
    let h = archive_fixture();
    rewrite_config(&h, |config| {
        config.replace(
            r#""cache:https://cache.nixos.org""#,
            r#""cache:https://empty.example", "cache:https://cache.nixos.org""#,
        )
    });
    h.git(&["commit", "-am", "test: use two caches"]);
    success(h.run_nfu(&["update"]));
    let lock = h.read_nfu_lock();
    assert!(lock.contains(&"c".repeat(40)), "{lock}");
}

#[test]
fn inconclusive_release_queries_and_unused_overlay_abort_promotion() {
    let h = archive_fixture();
    let locks = (h.read_flake_lock(), h.read_nfu_lock());
    for flag in ["inconclusive", "ignore-overlay"] {
        h.set_state(flag, "1");
        let out = h.run_nfu(&["update"]);
        assert!(!out.status.success(), "{flag}");
        assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), locks);
        h.clear_state(flag);
    }
}

#[test]
fn healthy_candidate_clears_release_without_querying_the_index() {
    let h = archive_fixture();
    let first = h.run_nfu(&["update"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(h.read_nfu_lock().contains("release"));
    let curl = h.bin_dir.join("curl");
    fs::write(curl, "#!/bin/sh\nexit 1\n").unwrap();
    h.clear_state(&format!("rule-{}:primary", "a".repeat(40)));
    let second = h.run_nfu(&["update"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
}

#[test]
fn release_build_records_history_without_committing_or_creating_refs() {
    let h = archive_fixture();
    let before = h.git(&["rev-parse", "HEAD"]);
    let result = h.run_nfu(&["update"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(h.read_nfu_lock().contains("release"));
    assert!(!history_path(&h).exists());
    success(h.run_nfu(&["build", "--json"]));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), before);
    assert!(!h.has_any_nfu_ref());
    assert!(h.repo_dir.join(".git/nfu/history.jsonl").exists());
}
