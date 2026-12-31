use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use super::harness::{
    FIXTURE_OUT_PATH, TestHarness, failure, history_path, json_failure, json_success, nix_calls,
    reject_non_regular_files, success, target_realizations,
};

#[test]
fn init_scaffolds_nfu_toml_and_nfu_lock() {
    let h = TestHarness::new("init");
    fs::remove_file(h.repo_dir.join("nfu.toml")).unwrap();
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let out = h.run_nfu(&["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(Path::new(&h.repo_dir.join("nfu.toml")).exists());
    assert!(Path::new(&h.repo_dir.join("nfu.lock")).exists());
    let toml = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    assert!(toml.contains("[targets.\"host\"]"));
    assert!(toml.contains("primary = \"nixpkgs\""));
    assert!(toml.contains("secondary = \"nixpkgs-stable\""));
    assert!(toml.contains("mode = \"auto\""));
    assert!(toml.contains(
        r#"order = ["primary", "cache:https://cache.nixos.org", "last_known_good", "secondary"]"#
    ));

    fs::remove_file(h.repo_dir.join("flake.lock")).unwrap();
    let out_exp = h.run_nfu(&["init", "--mode", "explicit", "--force"]);
    assert!(out_exp.status.success());
    let toml_exp = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    assert!(toml_exp.contains(r#"secondary = """#));
    assert!(toml_exp.contains("mode = \"explicit\""));
    assert!(
        toml_exp
            .contains(r#"order = ["primary", "cache:https://cache.nixos.org", "last_known_good"]"#)
    );
    let steps = success(out_exp);
    assert!(steps.contains("include = []"), "{steps}");
    assert!(steps.contains("to `nixpkgs.overlays`"), "{steps}");
    let readme = include_str!("../../README.md");
    for step in [
        "inputs.nfu.lib.mkOverlay",
        "git add nfu.toml nfu.lock",
        "nix flake lock",
        "nfu update --locked",
        "git diff HEAD",
        "nfu build",
    ] {
        assert!(steps.contains(step), "missing {step:?}: {steps}");
        assert!(readme.contains(step), "README.md does not teach {step:?}");
    }
}

#[test]
fn init_preserves_an_existing_lock_without_force_and_can_replace_invalid_config() {
    let h = TestHarness::new("init-preserve-existing-lock");
    let config = h.repo_dir.join("nfu.toml");
    let lock = h.repo_dir.join("nfu.lock");
    let original = b"{ \"version\": 1, \"targets\": {} }\n";
    fs::write(&lock, original).unwrap();
    fs::remove_file(&config).unwrap();
    let report = json_success(h.run_nfu(&["init", "--json"]));
    assert_eq!(report["createdLock"], false);
    assert_eq!(fs::read(&lock).unwrap(), original);

    fs::write(&config, [0xff, 0xfe]).unwrap();
    let report = json_success(h.run_nfu(&["init", "--force", "--json"]));
    assert_eq!(report["createdLock"], true);
    let raw = fs::read_to_string(&config).unwrap();
    assert!(raw.contains("lock_file = \"nfu.lock\""));
}

#[test]
fn init_searches_other_sections_and_rejects_unknown_targets_before_writing() {
    let h = TestHarness::new("preferred");
    let original = h.read_nfu_lock();
    let out = h.run_nfu(&["init", "--force", "--target", "bogus"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("host"));
    assert_eq!(h.read_nfu_lock(), original);
    assert!(h.git(&["status", "--porcelain"]).is_empty());
    let out = h.run_nfu(&["init", "--force", "--target", "home", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["attr"], "homeConfigurations.home");
    h.set_state("show-error", "1");
    let out = h.run_nfu(&["init", "--force", "--target", "fallback", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        report["discoveryWarning"]
            .as_str()
            .unwrap()
            .contains("nixosConfigurations.fallback")
    );
}

#[test]
fn init_discovers_opaque_home_configurations_and_honors_umask() {
    let h = TestHarness::new("opaque-home-init");
    h.set_state("show-opaque-home", "1");

    let out = h.run_nfu(&[
        "init",
        "--force",
        "--target",
        "user@host",
        "--mode",
        "explicit",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["target"], "user@host");
    assert_eq!(report["type"], "home-manager");
    assert_eq!(report["attr"], "homeConfigurations.\"user@host\"");
    assert_eq!(report["baselineValidated"], false);
    assert!(report["discoveryWarning"].is_null());

    for (mask, mode) in [("022", 0o644), ("077", 0o600)] {
        for file in ["nfu.toml", "nfu.lock"] {
            fs::remove_file(h.repo_dir.join(file)).unwrap();
        }
        let mut command = h.command("sh");
        command.args([
            "-c",
            r#"umask "$1" && exec "$2" init --target user@host --mode explicit"#,
            "sh",
            mask,
            env!("CARGO_BIN_EXE_nfu"),
        ]);
        let steps = success(command.output().unwrap());
        assert!(
            steps.contains("passed to homeManagerConfiguration")
                && steps.contains("inputs.nfu.homeManagerModules.default"),
            "{steps}"
        );
        for file in ["nfu.toml", "nfu.lock"] {
            let actual = fs::metadata(h.repo_dir.join(file))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(actual & 0o777, mode, "{file} under umask {mask}");
        }
    }
}

#[test]
fn init_force_rejects_non_regular_configuration_and_locks() {
    reject_non_regular_files(
        &["init", "--force", "--json"],
        &["nfu.lock", "flake.lock", "nfu.toml"],
    );
}

#[test]
fn init_respects_run_lock_and_rejects_empty_input_and_toml_symlink() {
    let h = TestHarness::new("init-lock-and-validation");

    // 1. init --force must fail when another instance holds run.lock.
    let lock_dir = h.repo_dir.join(".git/nfu");
    fs::create_dir_all(&lock_dir).unwrap();
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_dir.join("run.lock"))
        .unwrap();
    lock_file.try_lock().unwrap();
    let out = h.run_nfu(&["init", "--force"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another nfu instance is already running"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(lock_file);

    // 2. nfu.lock with empty source="input" must fail status.
    let orig_lock = h.read_nfu_lock();
    fs::write(
        h.repo_dir.join("nfu.lock"),
        r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"source":"input","input":"","reason":"cache-miss"}}}}}"#,
    )
    .unwrap();
    let out = h.run_nfu(&["status"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("non-empty 'input'"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::write(h.repo_dir.join("nfu.lock"), &orig_lock).unwrap();

    // 3. Symlinked nfu.toml must be rejected in load_config (status).
    let ext_toml = h.root.join("external.toml");
    fs::copy(h.repo_dir.join("nfu.toml"), &ext_toml).unwrap();
    fs::remove_file(h.repo_dir.join("nfu.toml")).unwrap();
    symlink(&ext_toml, h.repo_dir.join("nfu.toml")).unwrap();
    let out = h.run_nfu(&["status"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("symbolic links are not allowed"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn init_accepts_explicit_flake_attr_and_package_root() {
    let h = TestHarness::new("init-flake-attr");
    let attr = "packages.x86_64-linux.default";
    fs::write(
        h.repo_dir.join("flake.nix"),
        "{ outputs = _: { packages.x86_64-linux.default = {}; }; }\n",
    )
    .unwrap();
    let existing_config = fs::read(h.repo_dir.join("nfu.toml")).unwrap();
    failure(
        h.run_nfu(&["init", "--attr", attr, "--mode", "auto", "--force"]),
        2,
    );
    failure(
        h.run_nfu(&["init", "--pkgs-attr", "packages.x86_64-linux", "--force"]),
        2,
    );
    assert_eq!(
        fs::read(h.repo_dir.join("nfu.toml")).unwrap(),
        existing_config
    );

    fs::remove_file(h.repo_dir.join("nfu.toml")).unwrap();
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let default = json_success(h.run_nfu(&["init", "--attr", attr, "--json"]));
    assert_eq!(default["target"], "default");
    assert_eq!(default["type"], "flake-attr");
    assert_eq!(default["attr"], attr);
    let cfg_raw = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    let cfg: toml::Value = toml::from_str(&cfg_raw).unwrap();
    assert_eq!(
        cfg["targets"]["default"]["type"].as_str(),
        Some("flake-attr")
    );
    assert_eq!(cfg["targets"]["default"]["attr"].as_str(), Some(attr));
    assert!(cfg["targets"]["default"].get("pkgs_attr").is_none());
    assert_eq!(cfg["packages"]["mode"].as_str(), Some("explicit"));
    assert!(cfg["packages"]["include"].as_array().unwrap().is_empty());
    assert!(h.repo_dir.join("nfu.lock").is_file());

    h.clear_state("nix-calls");
    assert!(json_success(h.run_nfu(&["update", "--json"]))["targets"]["default"].is_object());
    assert_eq!(
        json_success(h.run_nfu(&["build", "--json"]))["outPaths"],
        serde_json::json!([FIXTURE_OUT_PATH])
    );
    let calls = nix_calls(&h);
    let target = format!(".#{attr}");
    assert_eq!(target_realizations(&calls, &target), 1, "{calls:?}");
    assert!(
        calls.iter().all(|call| !call.contains("discoverExplicit")
            && !call.contains(".pkgs.")
            && (!call.starts_with("build ") || call.contains(&target))),
        "{calls:?}"
    );

    let app = json_success(h.run_nfu(&[
        "init",
        "--attr",
        attr,
        "--target",
        "app",
        "--pkgs-attr",
        "packages.x86_64-linux",
        "--mode",
        "explicit",
        "--force",
        "--json",
    ]));
    assert_eq!(app["target"], "app");
    assert_eq!(app["type"], "flake-attr");
    assert_eq!(app["attr"], attr);
    let cfg_raw = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    let cfg: toml::Value = toml::from_str(&cfg_raw).unwrap();
    assert_eq!(
        cfg["targets"]["app"]["pkgs_attr"].as_str(),
        Some("packages.x86_64-linux")
    );

    let history_before = fs::read(history_path(&h)).unwrap();
    let missing = json_failure(
        h.run_nfu(&[
            "init",
            "--attr",
            "packages.x86_64-linux.default-missing",
            "--force",
            "--validate-baseline",
            "--json",
        ]),
        1,
    );
    assert!(missing.contains("default-missing"), "{missing}");
    assert!(
        missing.contains("baseline validation failed after writing"),
        "{missing}"
    );
    let generated = fs::read_to_string(h.repo_dir.join("nfu.toml")).unwrap();
    assert!(generated.contains("packages.x86_64-linux.default-missing"));
    assert!(h.repo_dir.join("nfu.lock").is_file());
    assert_eq!(fs::read(history_path(&h)).unwrap(), history_before);
}

#[test]
fn baseline_validation_shows_the_progress_of_build() {
    let h = TestHarness::new("init-progress");
    let init = |attr: &str, extra: &[&str]| {
        h.run_nfu(&[&["init", "--force", "--attr", attr], extra].concat())
    };
    let attr = "packages.x86_64-linux.default";
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();

    for extra in [
        &["--validate-baseline"][..],
        &["--validate-baseline", "--verbose"],
    ] {
        let out = init(attr, extra);
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert!(out.status.success(), "{stderr}");
        assert!(stderr.contains("[nfu] Building 'default'"), "{stderr}");
        assert!(stdout.contains("baseline"), "{stdout}");
        assert!(!stdout.contains("[nfu]"), "{stdout}");
    }

    let out = init(attr, &["--validate-baseline", "--json", "--verbose"]);
    json_success(out.clone());
    assert!(
        !text(&out.stderr).contains("[nfu]"),
        "{}",
        text(&out.stderr)
    );

    let stderr = text(&init(attr, &["--verbose"]).stderr);
    assert!(!stderr.contains("[nfu]"), "{stderr}");

    let missing = "packages.x86_64-linux.default-missing";
    let stderr = failure(init(missing, &["--validate-baseline"]), 1);
    assert!(stderr.contains("[nfu] "), "{stderr}");
    assert!(
        stderr.contains("baseline validation failed after writing"),
        "{stderr}"
    );
}
