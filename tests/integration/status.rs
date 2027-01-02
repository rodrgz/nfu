use std::fs;

use super::harness::{TestHarness, json_failure, json_success, rewrite_output};

#[test]
fn status_tracks_exact_pair_target_and_installable() {
    let h = TestHarness::new("pair-status");
    let status = || json_success(h.run_nfu(&["status", "--target", "host", "--json"]));
    assert_eq!(status()["lockPairStatus"], "pending");
    assert!(status()["lastSuccessfulBuild"].is_null());
    json_success(h.run_nfu(&["build", "--json"]));
    let validated = status();
    assert_eq!(validated["lockPairStatus"], "validated");
    let last = &validated["lastSuccessfulBuild"];
    assert!(last.as_str().is_some_and(|value| !value.is_empty()));

    for name in ["flake.lock", "nfu.lock"] {
        let path = h.repo_dir.join(name);
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{original}\n ")).unwrap();
        let pending = status();
        // The layout of the override lock does not change what gets built.
        let expected = if name == "flake.lock" {
            "pending"
        } else {
            "validated"
        };
        assert_eq!(pending["lockPairStatus"], expected, "{name}");
        assert_eq!(pending["lastSuccessfulBuild"], *last, "{name}");
        fs::remove_file(&path).unwrap();
        assert_eq!(status()["lockPairStatus"], "missing", "{name}");
        fs::write(&path, "{invalid").unwrap();
        let stderr = json_failure(h.run_nfu(&["status", "--json"]), 1);
        assert!(stderr.contains(name), "{stderr}");
        fs::write(&path, original).unwrap();
        assert_eq!(status()["lockPairStatus"], "validated", "{name}");
    }
    let point_at = |attr: &str| {
        rewrite_output(&h, |output| {
            output["targets"]["host"]["attr"] = attr.into();
        });
    };
    point_at("nixosConfigurations.other");
    let pending = status();
    assert_eq!(pending["lockPairStatus"], "pending");
    assert_eq!(pending["lastSuccessfulBuild"], *last);
    json_success(h.run_nfu(&["build", "--target", "host", "--json"]));
    point_at("nixosConfigurations.host");
    assert_eq!(status()["lockPairStatus"], "validated");
    // The edits of the output are edits of flake.nix, so the source is the
    // same again only once they are undone.
    rewrite_output(&h, |output| {
        output["targets"]["remote"] = serde_json::json!({"attr": "nixosConfigurations.host"});
    });
    let remote = json_success(h.run_nfu(&["status", "--target", "remote", "--json"]));
    assert_eq!(remote["lockPairStatus"], "pending");
    assert!(remote["lastSuccessfulBuild"].is_null());
}

#[test]
fn status_tells_a_changed_source_from_changed_overrides() {
    let h = TestHarness::new("source-changed");
    rewrite_output(&h, |output| {
        output["targets"]["other"] = serde_json::json!({"attr": "nixosConfigurations.other"});
    });
    h.git(&["commit", "-am", "test: two targets"]);
    let status = || {
        let report = json_success(h.run_nfu(&["status", "--target", "host", "--json"]));
        report["lockPairStatus"].as_str().unwrap().to_owned()
    };
    let write_lock = |target: &str, reason: &str| {
        let lock = serde_json::json!({
            "version": 1,
            "targets": {(target): {"primary": "nixpkgs", "overrides": {"qutebrowser": {
                "source": "input", "input": "nixpkgs-stable", "reason": reason, "detail": "",
            }}}},
        });
        fs::write(
            h.repo_dir.join("nfu.lock"),
            serde_json::to_string_pretty(&lock).unwrap(),
        )
        .unwrap();
    };
    write_lock("host", "cache-miss");
    json_success(h.run_nfu(&["build", "--target", "host", "--json"]));
    assert_eq!(status(), "validated");

    // Why it was overridden does not change what is built.
    write_lock("host", "eval-failure");
    assert_eq!(status(), "validated");
    // Another target's overrides are not this target's.
    write_lock("other", "cache-miss");
    assert_eq!(status(), "pending");
    write_lock("host", "cache-miss");
    let both = fs::read_to_string(h.repo_dir.join("nfu.lock")).unwrap();
    let mut both: serde_json::Value = serde_json::from_str(&both).unwrap();
    both["targets"]["other"] = both["targets"]["host"].clone();
    fs::write(
        h.repo_dir.join("nfu.lock"),
        serde_json::to_string_pretty(&both).unwrap(),
    )
    .unwrap();
    assert_eq!(status(), "validated");

    let flake = h.repo_dir.join("flake.nix");
    let original = fs::read_to_string(&flake).unwrap();
    fs::write(&flake, format!("{original}\n# edited\n")).unwrap();
    assert_eq!(status(), "source-changed");
    h.git(&["add", "flake.nix"]);
    assert_eq!(status(), "source-changed");
    fs::write(&flake, &original).unwrap();
    h.git(&["add", "flake.nix"]);
    assert_eq!(status(), "validated");

    fs::write(h.repo_dir.join("new.nix"), "{ }\n").unwrap();
    assert_eq!(status(), "validated", "Nix does not see untracked files");
    h.git(&["add", "new.nix"]);
    assert_eq!(status(), "source-changed");
    let report = String::from_utf8(h.run_nfu(&["status", "--target", "host"]).stdout).unwrap();
    assert!(report.contains("source-changed"), "{report}");
}
