use std::fs;

use super::harness::{TestHarness, json_failure, json_success, nix_calls, rewrite_config, success};

#[test]
fn preview_preserves_checkout_and_reports_fallback() {
    let h = TestHarness::new("plan");
    let head_before = h.git(&["rev-parse", "HEAD"]);
    h.set_next_flake_lock("rev-P", "sha256-hash-P=", "other-P");
    h.set_state("rule-rev-P:primary", "cache-miss");

    let out = h.run_nfu(&["update", "--dry-run", "-v"]);
    assert!(
        out.status.success(),
        "plan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("batch dry-run:"));
    assert!(stderr.contains("resolved via nixpkgs-stable"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("[opened] qutebrowser"));
    assert!(stdout.contains("nixpkgs"));
    assert_eq!(h.git(&["rev-parse", "HEAD"]), head_before);
    assert!(h.read_flake_lock().contains("\"rev\": \"rev-init\""));
    assert!(!h.read_nfu_lock().contains("qutebrowser"));
    assert!(!h.has_any_nfu_ref());
    assert!(!h.repo_dir.join(".git/nfu/history.jsonl").exists());
}

#[test]
fn preview_isolates_single_broken_package_during_batched_dry_run() {
    let h = TestHarness::new("plan-isolate-broken");
    let config_path = h.repo_dir.join("nfu.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        config.replace(
            "include = [\"qutebrowser\"]",
            "include = [\"hello\", \"qutebrowser\"]",
        ),
    )
    .unwrap();
    h.git(&["add", "nfu.toml"]);
    h.git(&["commit", "-m", "chore: manage hello and qutebrowser"]);

    h.set_next_flake_lock("rev-ISO", "sha256-hash-ISO=", "other-ISO");
    h.set_state("rule-rev-ISO:primary", "eval-fail");

    let out = h.run_nfu(&["update", "--dry-run", "--json"]);
    assert!(
        out.status.success(),
        "plan --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid plan JSON");
    let overrides = report["activeOverrides"]
        .as_object()
        .expect("activeOverrides object");
    assert_eq!(
        overrides.len(),
        1,
        "expected only qutebrowser override: {overrides:?}"
    );
    assert_eq!(overrides["qutebrowser"]["input"], "nixpkgs-stable");
    assert_eq!(overrides["qutebrowser"]["reason"], "eval-failure");
    assert!(!overrides.contains_key("hello"));
}

#[test]
fn preview_replaces_tracked_links_without_touching_their_referents() {
    let h = TestHarness::new("link-overlay");
    let external = h.root.join("sample");
    fs::write(&external, "before").unwrap();
    let link = h.repo_dir.join(" configuração\n.nix ");
    std::os::unix::fs::symlink(&external, &link).unwrap();
    let removed = h.repo_dir.join("deleted");
    let changed = h.repo_dir.join("changed");
    fs::write(&changed, "file").unwrap();
    std::os::unix::fs::symlink("dangling", &removed).unwrap();
    h.git(&["add", "."]);
    h.git(&["commit", "-m", "test: track a symlink"]);
    fs::remove_file(&removed).unwrap();
    fs::remove_file(&changed).unwrap();
    std::os::unix::fs::symlink("missing", &changed).unwrap();
    h.set_state("inspect-overlay", "1");
    fs::remove_file(&link).unwrap();
    fs::write(&link, "after").unwrap();
    h.set_next_flake_lock("rev-P", "sha256-hash-P=", "other-P");
    let out = h.run_nfu(&["update", "--dry-run", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&external).unwrap(), "before");
    assert_eq!(fs::read_to_string(&link).unwrap(), "after");
}

#[test]
fn preview_and_update_reject_flag_like_and_nonexistent_inputs() {
    let h = TestHarness::new("input-validation");
    for arg in ["", "   "] {
        let out = h.run_nfu(&[
            "init",
            "--force",
            "--attr",
            "packages.host",
            "--target",
            arg,
        ]);
        assert_eq!(out.status.code(), Some(2));
    }
    assert!(nix_calls(&h).is_empty());
    h.set_state("check-update-inputs", "1");

    for args in [
        vec!["update", "--dry-run", "--input=--version"],
        vec!["update", "--dry-run", "--input", ""],
        vec!["update", "--input=--help"],
        vec!["update", "--input", "   "],
    ] {
        let out = h.run_nfu(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("invalid input name"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let out = h.run_nfu(&["update", "--dry-run", "--input", "nonexistent-foo"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("'nonexistent-foo' does not match any input of this flake"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn preview_and_update_agree_on_nfu_lock_changed_when_lock_absent_or_migrating() {
    // 1. Absent nfu.lock + fallback.enable = false + unchanged flake.lock -> plan and update agree (`nfuLockChanged = true`).
    let h = TestHarness::new("plan-update-absent-lock");

    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    h.git(&["rm", "nfu.lock"]);
    let cfg_path = h.repo_dir.join("nfu.toml");
    let orig_cfg = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        orig_cfg.replace("[fallback]\nenable = true", "[fallback]\nenable = false"),
    )
    .unwrap();
    h.git(&[
        "commit",
        "-am",
        "chore: remove nfu.lock and disable fallback",
    ]);

    let plan_out = h.run_nfu(&["update", "--dry-run", "--input", "nixpkgs", "--json"]);
    assert!(
        plan_out.status.success(),
        "{}",
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan_json: serde_json::Value = serde_json::from_slice(&plan_out.stdout).unwrap();
    assert_eq!(plan_json["flakeLockChanged"], false);
    assert_eq!(plan_json["nfuLockChanged"], true);
    assert!(!h.repo_dir.join("nfu.lock").exists());

    let upd_out = h.run_nfu(&["update", "--input", "nixpkgs", "--json"]);
    assert!(
        upd_out.status.success(),
        "{}",
        String::from_utf8_lossy(&upd_out.stderr)
    );
    let upd_json: serde_json::Value = serde_json::from_slice(&upd_out.stdout).unwrap();
    assert_eq!(upd_json["flakeLockChanged"], plan_json["flakeLockChanged"]);
    assert_eq!(upd_json["nfuLockChanged"], plan_json["nfuLockChanged"]);
    assert!(h.repo_dir.join("nfu.lock").exists());

    // 2. Existing valid empty nfu.lock + unchanged flake.lock -> both report false.
    let plan2 = h.run_nfu(&["update", "--dry-run", "--input", "nixpkgs", "--json"]);
    assert!(plan2.status.success());
    let plan2_json: serde_json::Value = serde_json::from_slice(&plan2.stdout).unwrap();
    let upd2 = h.run_nfu(&["update", "--input", "nixpkgs", "--json"]);
    assert!(upd2.status.success());
    let upd2_json: serde_json::Value = serde_json::from_slice(&upd2.stdout).unwrap();
    assert_eq!(plan2_json["flakeLockChanged"], false);
    assert_eq!(plan2_json["nfuLockChanged"], false);
    assert_eq!(plan2_json["nfuLockChanged"], upd2_json["nfuLockChanged"]);

    // 3. Multi-target config with legacy global override in nfu.lock and identical effective overrides -> both report true.
    let global_override_lock = "{\n  \"overrides\": {\n    \"qutebrowser\": {\n      \"source\": \"input\",\n      \"input\": \"nixpkgs-stable\",\n      \"reason\": \"cache-miss\"\n    }\n  },\n  \"version\": 1\n}\n";
    fs::write(h.repo_dir.join("nfu.lock"), global_override_lock).unwrap();
    fs::write(
        &cfg_path,
        format!(
            "{}\n[targets.server]\ntype = \"nixos\"\nattr = \"nixosConfigurations.server\"\nchecks = false\n",
            orig_cfg.replace(
                "[fallback]\nenable = true",
                "[fallback]\nenable = true\norder = [\"primary\", \"secondary\"]",
            )
        ),
    )
    .unwrap();
    h.git(&["add", "nfu.toml", "nfu.lock"]);
    h.git(&[
        "commit",
        "-m",
        "chore: multi-target with legacy global override",
    ]);
    h.set_state("rule-rev-init:primary", "cache-miss");

    let plan_multi = h.run_nfu(&["update", "--dry-run", "--target", "host", "--json"]);
    assert!(
        plan_multi.status.success(),
        "{}",
        String::from_utf8_lossy(&plan_multi.stderr)
    );
    let plan_multi_json: serde_json::Value = serde_json::from_slice(&plan_multi.stdout).unwrap();
    assert_eq!(plan_multi_json["flakeLockChanged"], false);
    assert_eq!(plan_multi_json["nfuLockChanged"], true);
    assert_eq!(h.read_nfu_lock(), global_override_lock);

    let upd_multi = h.run_nfu(&["update", "--target", "host", "--json"]);
    assert!(
        upd_multi.status.success(),
        "{}",
        String::from_utf8_lossy(&upd_multi.stderr)
    );
    let upd_multi_json: serde_json::Value = serde_json::from_slice(&upd_multi.stdout).unwrap();
    assert_eq!(
        upd_multi_json["flakeLockChanged"],
        plan_multi_json["flakeLockChanged"]
    );
    assert_eq!(
        upd_multi_json["nfuLockChanged"],
        plan_multi_json["nfuLockChanged"]
    );
    let migrated: serde_json::Value = serde_json::from_str(&h.read_nfu_lock()).unwrap();
    assert!(
        migrated["overrides"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
    );
    assert_eq!(
        migrated["targets"]["host"]["overrides"]["qutebrowser"]["input"],
        "nixpkgs-stable"
    );
}

#[test]
fn update_preview_is_checkout_local_and_preserves_locks() {
    let h = TestHarness::new("preview-checkout");
    let preview_path = h.repo_dir.join(".git/nfu/preview.json");
    let before = (h.read_flake_lock(), h.read_nfu_lock());
    h.set_next_flake_lock("rev-main", "sha256-main=", "other-main");
    let report = json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
    assert_eq!(report["phase"], "preview");
    assert_eq!((h.read_flake_lock(), h.read_nfu_lock()), before);
    let main_preview = fs::read(&preview_path).unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&main_preview).unwrap();
    assert_eq!(stored["version"], 2);
    assert_eq!(stored["report"]["phase"], "preview");

    let linked = h.root.join("linked");
    h.git(&["worktree", "add", "-b", "linked", linked.to_str().unwrap()]);
    fs::remove_file(linked.join("flake.lock")).unwrap();
    fs::remove_file(linked.join("nfu.lock")).unwrap();
    h.set_next_flake_lock("rev-linked", "sha256-linked=", "other-linked");
    let in_linked = h
        .nfu_command(&["update", "--dry-run", "--json"])
        .current_dir(&linked)
        .output()
        .unwrap();
    assert_eq!(json_success(in_linked)["phase"], "preview");
    assert!(!linked.join("flake.lock").exists());
    assert!(!linked.join("nfu.lock").exists());
    assert_eq!(fs::read(preview_path).unwrap(), main_preview);
    let linked_preview: serde_json::Value = serde_json::from_slice(
        &fs::read(h.repo_dir.join(".git/worktrees/linked/nfu/preview.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(linked_preview["version"], 2);
    assert_eq!(linked_preview["report"]["phase"], "preview");
    assert!(
        linked_preview["flakeLock"]
            .as_str()
            .unwrap()
            .contains("rev-linked")
    );
}

#[test]
fn update_discards_preview_from_older_discovery_rules() {
    let h = TestHarness::new("preview-old-discovery-rules");
    let path = h.repo_dir.join(".git/nfu/preview.json");
    h.set_next_flake_lock("rev-preview", "sha256-preview=", "other-preview");
    json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
    let mut stored: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    stored["version"] = 1.into();
    fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
    h.set_next_flake_lock("rev-new", "sha256-new=", "other-new");
    let result = json_success(h.run_nfu(&["update", "--json"]));
    assert_eq!(result["previewReused"], false);
    assert!(h.read_flake_lock().contains("rev-new"));
}

#[test]
fn update_consumes_exact_preview_even_after_upstream_moves() {
    for changed in [true, false] {
        let h = TestHarness::new("preview-consume");
        let path = h.repo_dir.join(".git/nfu/preview.json");
        if changed {
            h.set_next_flake_lock("rev-planned", "sha256-planned=", "other-planned");
            h.set_state("rule-rev-planned:primary", "cache-miss");
        }
        json_success(h.run_nfu(&["update", "--dry-run", "--json"]));
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        h.set_next_flake_lock("rev-newer", "sha256-newer=", "other-newer");
        h.clear_state("nix-calls");
        let prepared = json_success(h.run_nfu(&["update", "--json"]));
        assert_eq!(prepared["previewReused"], true);
        assert_eq!(prepared["phase"], "prepared");
        assert_eq!(h.read_flake_lock(), saved["flakeLock"].as_str().unwrap());
        assert_eq!(h.read_nfu_lock(), saved["nfuLock"].as_str().unwrap());
        assert!(
            h.read_flake_lock()
                .contains(if changed { "rev-planned" } else { "rev-init" })
        );
        assert_eq!(prepared["flakeLockChanged"], changed);
        assert_eq!(prepared["nfuLockChanged"], changed);
        let reused_calls = nix_calls(&h);
        assert!(
            reused_calls
                .iter()
                .all(|line| !line.starts_with("flake update")
                    && !line.starts_with("build ")
                    && !line.starts_with("eval ")
                    && !line.starts_with("path-info")),
            "{reused_calls:?}"
        );
        assert!(!path.exists());

        h.clear_state("nix-calls");
        let fresh = json_success(h.run_nfu(&["update", "--json"]));
        assert_eq!(fresh["previewReused"], false);
        assert!(h.read_flake_lock().contains("rev-newer"));
        assert!(
            nix_calls(&h)
                .iter()
                .any(|line| line.starts_with("flake update"))
        );
    }
}

#[test]
fn update_preview_explains_invalidation() {
    for (changed, label) in [
        ("target", "target"),
        ("input", "input selection"),
        ("locked", "refresh mode"),
        ("head", "HEAD"),
        ("flake.lock", "flake.lock"),
        ("nfu.lock", "override lock"),
        ("tracked", "tracked source"),
        ("staged", "tracked source"),
        ("config", "configuration"),
        ("settings", "Nix settings"),
        ("history", "history"),
        ("missing", ""),
        ("unreadable", "unreadable"),
    ] {
        let h = TestHarness::new(&format!("preview-{changed}"));
        if changed == "config" {
            // nfu reads checkout-local configuration even when Git excludes it from the flake.
            h.git(&["rm", "--cached", "nfu.toml"]);
            h.git(&["commit", "-m", "test: use checkout-local config"]);
        }
        if changed == "target" {
            rewrite_config(&h, |cfg| {
                cfg + "\n[targets.other]\ntype = \"nixos\"\nattr = \"nixosConfigurations.other\"\nchecks = false\n"
            });
            let no_target = json_failure(h.run_nfu(&["update", "--dry-run", "--json"]), 1);
            assert!(no_target.contains("--target"), "{no_target}");
        }
        h.set_next_flake_lock("rev-planned", "sha256-planned=", "other-planned");
        let preview =
            json_success(h.run_nfu(&["update", "--target", "host", "--dry-run", "--json"]));
        assert_eq!(preview["target"], "host");
        let mut args = vec!["update", "--json"];
        let path = h.repo_dir.join(".git/nfu/preview.json");
        match changed {
            "target" => args.extend(["--target", "other"]),
            "input" => args.extend(["--input", "other"]),
            "locked" => args.push("--locked"),
            "head" => {
                h.git(&["commit", "--allow-empty", "-m", "test: move preview HEAD"]);
            }
            "flake.lock" | "nfu.lock" => {
                let lock = h.repo_dir.join(changed);
                let old = fs::read_to_string(&lock).unwrap();
                fs::write(lock, format!("{old}\n ")).unwrap();
            }
            "tracked" => fs::write(
                h.repo_dir.join("flake.nix"),
                "{ outputs = _: {}; } # local\n",
            )
            .unwrap(),
            "staged" => {
                fs::write(h.repo_dir.join("new.nix"), "{ }").unwrap();
                h.git(&["add", "new.nix"]);
            }
            "config" => rewrite_config(&h, |cfg| cfg.replace("checks = true", "checks = false")),
            "settings" => h.set_state(
                "effective-nix-config",
                r#"{"substituters":{"value":["https://user:secret-cache@example.test"]}}"#,
            ),
            "history" => {
                success(h.run_nfu(&["build", "--json"]));
            }
            "missing" => fs::remove_file(path).unwrap(),
            "unreadable" => fs::write(path, "truncated json {").unwrap(),
            _ => unreachable!(),
        }

        h.set_next_flake_lock(
            "rev-replacement",
            "sha256-replacement=",
            "other-replacement",
        );
        h.clear_state("nix-calls");
        let fresh = json_success(h.run_nfu(&args));
        assert!(
            !h.repo_dir.join(".git/nfu/preview.json").exists(),
            "{changed}"
        );
        assert_eq!(fresh["phase"], "prepared", "{changed}: {fresh}");
        assert_eq!(fresh["previewReused"], false, "{changed}: {fresh}");
        if changed != "locked" {
            assert!(
                nix_calls(&h)
                    .iter()
                    .any(|line| line.starts_with("flake update")),
                "{changed}"
            );
            assert!(h.read_flake_lock().contains("rev-replacement"), "{changed}");
        }
        if !label.is_empty() {
            let notes = fresh["notes"].as_array().unwrap();
            if changed == "unreadable" {
                assert!(
                    notes
                        .iter()
                        .any(|note| note.as_str().unwrap().contains(label)),
                    "{changed}: {fresh}"
                );
            } else {
                let categories = notes.iter().find_map(|note| {
                    note.as_str()
                        .unwrap()
                        .strip_prefix("Saved preview invalidated: ")
                });
                assert_eq!(
                    categories,
                    Some(format!("{label}.").as_str()),
                    "{changed}: {fresh}"
                );
            }
        }
        if changed == "target" {
            assert_eq!(fresh["target"], "other");
        } else {
            assert_eq!(fresh["target"], "host");
        }
    }

    // The effective settings enter the preview identity without storing raw cache credentials.
    let h = TestHarness::new("preview-digest-redaction");
    h.set_state(
        "effective-nix-config",
        r#"{"substituters":{"value":["https://user:secret-cache@example.test"]}}"#,
    );
    json_success(h.run_nfu(&["update", "--locked", "--dry-run", "--json"]));
    let preview = fs::read_to_string(h.repo_dir.join(".git/nfu/preview.json")).unwrap();
    assert!(!preview.contains("secret-cache"), "{preview}");
}
