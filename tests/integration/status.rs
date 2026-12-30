use std::fs;

use super::harness::{TestHarness, json_failure, json_success, rewrite_config};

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
        assert_eq!(pending["lockPairStatus"], "pending", "{name}");
        assert_eq!(pending["lastSuccessfulBuild"], *last, "{name}");
        fs::remove_file(&path).unwrap();
        assert_eq!(status()["lockPairStatus"], "missing", "{name}");
        fs::write(&path, "{invalid").unwrap();
        let stderr = json_failure(h.run_nfu(&["status", "--json"]), 1);
        assert!(stderr.contains(name), "{stderr}");
        fs::write(&path, original).unwrap();
        assert_eq!(status()["lockPairStatus"], "validated", "{name}");
    }
    rewrite_config(&h, |cfg| {
        cfg.replace("nixosConfigurations.host", "nixosConfigurations.other")
    });
    let pending = status();
    assert_eq!(pending["lockPairStatus"], "pending");
    assert_eq!(pending["lastSuccessfulBuild"], *last);
    json_success(h.run_nfu(&["build", "--target", "host", "--json"]));
    rewrite_config(&h, |cfg| {
        cfg.replace("nixosConfigurations.other", "nixosConfigurations.host")
    });
    assert_eq!(status()["lockPairStatus"], "validated");
    rewrite_config(&h, |cfg| {
        cfg + "\n[targets.remote]\ntype = \"nixos\"\nattr = \"nixosConfigurations.host\"\n"
    });
    let remote = json_success(h.run_nfu(&["status", "--target", "remote", "--json"]));
    assert_eq!(remote["lockPairStatus"], "pending");
    assert!(remote["lastSuccessfulBuild"].is_null());
}
