use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::harness::{
    FIXTURE_OUT_PATH, TestHarness, failure, flake_nix, json_success, make_flake_lock, nix_calls,
    reject_non_regular_files, rewrite_output, success, target_realizations, write_stable_override,
};

/// A flake that has no `nfu` output yet.
const BARE_FLAKE: &str = "{ outputs = _: {}; }\n";

fn bare(name: &str) -> TestHarness {
    let h = TestHarness::new(name);
    fs::write(h.repo_dir.join("flake.nix"), BARE_FLAKE).unwrap();
    h
}

fn flake(h: &TestHarness) -> String {
    fs::read_to_string(h.repo_dir.join("flake.nix")).unwrap()
}

fn lock_json(h: &TestHarness) -> serde_json::Value {
    serde_json::from_str(&h.read_nfu_lock()).unwrap()
}

fn empty_lock() -> serde_json::Value {
    serde_json::json!({"version": 1, "targets": {}})
}

fn assert_has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "missing {part:?}: {text}");
    }
}

#[test]
fn init_writes_only_an_empty_lock_and_prints_what_to_add() {
    let h = bare("init");
    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let steps = success(h.run_nfu(&["init"]));
    assert_eq!(lock_json(&h), empty_lock());
    assert_eq!(flake(&h), BARE_FLAKE);
    assert!(!h.repo_dir.join("nfu.toml").exists());
    assert_has(
        &steps,
        &[
            r#"url = "github:rodrgz/nfu";"#,
            r#"inputs.nixpkgs.follows = "nixpkgs";"#,
            "specialArgs = { inherit inputs; };",
            "imports = [ inputs.nfu.nixosModules.default ];",
            "enable = true;",
            "applyOverlay = true;",
            "lockFile = ./nfu.lock;",
            r#"target = "host";"#,
            r#"packages.mode = "auto";"#,
            r#"inputs.secondary = "nixpkgs-stable";"#,
        ],
    );
    // Only what differs from the defaults is set.
    assert!(!steps.contains("inputs.primary"), "{steps}");
    assert!(!steps.contains("fallback"), "{steps}");

    let readme = include_str!("../../README.md");
    for step in [
        "imports = [ inputs.nfu.nixosModules.default ];",
        "specialArgs = { inherit inputs; };",
        "inputs.nfu.lib.mkOverlay",
        "nfu.targets = nfu.lib.hosts self;",
        "git add flake.nix nfu.lock",
        "nix flake lock",
        "nfu update --locked",
        "git diff HEAD",
        "nfu build",
    ] {
        assert!(readme.contains(step), "README.md does not teach {step:?}");
        if step != "inputs.nfu.lib.mkOverlay" {
            assert!(steps.contains(step), "missing {step:?}: {steps}");
        }
    }

    fs::remove_file(h.repo_dir.join("flake.lock")).unwrap();
    let steps = success(h.run_nfu(&["init", "--mode", "explicit"]));
    assert_has(&steps, &["packages.include = [ ];"]);
    assert!(!steps.contains("packages.mode"), "{steps}");
    assert!(!steps.contains("inputs.secondary"), "{steps}");

    // Inputs with other names.
    fs::write(
        h.repo_dir.join("flake.lock"),
        make_flake_lock("rev-init", "sha256-init=", "other-init")
            .replace(
                r#""nixpkgs": "nixpkgs_3""#,
                r#""nixpkgs-unstable": "nixpkgs_3""#,
            )
            .replace(
                r#""nixpkgs-stable": "nixpkgs-stable""#,
                r#""stable": "nixpkgs-stable""#,
            ),
    )
    .unwrap();
    let steps = success(h.run_nfu(&["init"]));
    assert_has(
        &steps,
        &[
            r#"inputs.nixpkgs.follows = "nixpkgs-unstable";"#,
            r#"inputs.primary = "nixpkgs-unstable";"#,
            r#"inputs.secondary = "stable";"#,
        ],
    );
}

#[test]
fn init_of_a_configured_flake_prints_only_the_remaining_steps() {
    let h = TestHarness::new("init-configured");
    let original = (flake(&h), h.read_nfu_lock());
    let report = json_success(h.run_nfu(&["init", "--json"]));
    assert_eq!(report["configuredTargets"], serde_json::json!(["host"]));
    assert_eq!(report["createdLock"], false);
    assert_eq!(report["target"], "host");
    assert_eq!(report["attr"], "nixosConfigurations.host");
    assert!(report["discoveryWarning"].is_null(), "{report}");

    let steps = success(h.run_nfu(&["init"]));
    assert_has(
        &steps,
        &[
            "already has a valid `nfu` output",
            "git add flake.nix nfu.lock",
            "nfu update --locked --target host\n",
            "nfu build --target host",
        ],
    );
    assert!(!steps.contains("inputs.nfu"), "{steps}");
    assert_eq!((flake(&h), h.read_nfu_lock()), original);

    write_stable_override(&h, "qutebrowser");
    success(h.run_nfu(&["init", "--force"]));
    assert_eq!(lock_json(&h), empty_lock());

    // A target that the output does not have still gets the whole snippet.
    let report = json_success(h.run_nfu(&["init", "--target", "home", "--json"]));
    assert!(report["configuredTargets"].is_null(), "{report}");
    assert_eq!(report["attr"], "homeConfigurations.home");

    // So does a flake that does not evaluate yet.
    h.set_state("outputs-error", "error: syntax error, unexpected '}'");
    let report = json_success(h.run_nfu(&["init", "--json"]));
    assert!(report["configuredTargets"].is_null(), "{report}");
    assert!(report["discoveryWarning"].is_null(), "{report}");
    assert!(success(h.run_nfu(&["init"])).contains("nfu.targets = nfu.lib.hosts self;"));
    h.clear_state("outputs-error");

    // An output that is there and fails is worth a warning.
    h.set_state("nfu-output-error", "error: nfu.lib.hosts: repeated name");
    let report = json_success(h.run_nfu(&["init", "--json"]));
    assert!(report["configuredTargets"].is_null(), "{report}");
    let warning = report["discoveryWarning"].as_str().unwrap();
    assert_has(
        warning,
        &["could not read the `nfu` output", "repeated name"],
    );
    h.clear_state("nfu-output-error");

    rewrite_output(&h, |output| output["bogus"] = true.into());
    let report = json_success(h.run_nfu(&["init", "--json"]));
    assert!(report["configuredTargets"].is_null(), "{report}");
    let warning = report["discoveryWarning"].as_str().unwrap();
    assert_has(warning, &["is not valid", "bogus"]);
}

#[test]
fn init_quotes_the_target_in_the_commands_that_it_prints() {
    let h = TestHarness::new("init-quoted-target");
    rewrite_output(&h, |output| {
        let host = output["targets"]["host"].clone();
        output["targets"]["it's my host"] = host;
    });
    let steps = success(h.run_nfu(&["init", "--target", "it's my host"]));
    assert_has(&steps, &[r"nfu build --target 'it'\''s my host'"]);
}

#[test]
fn the_printed_commands_work_for_a_target_that_looks_like_an_option() {
    let h = TestHarness::new("init-dashed-target");
    rewrite_output(&h, |output| {
        let host = output["targets"]["host"].take();
        output["targets"] = serde_json::json!({"-host": host});
    });
    let steps = success(h.run_nfu(&["init", "--target=-host"]));
    let commands: Vec<Vec<&str>> = steps
        .lines()
        .filter_map(|line| line.trim().strip_prefix("nfu "))
        .map(|command| command.split(' ').collect())
        .collect();
    assert_eq!(commands.len(), 2, "{steps}");
    for command in commands {
        success(h.run_nfu(&command));
    }
}

#[test]
fn init_preserves_an_existing_lock_without_force_and_can_replace_an_invalid_one() {
    let h = bare("init-preserve-existing-lock");
    let lock = h.repo_dir.join("nfu.lock");
    let original = b"{ \"version\": 1, \"targets\": {} }\n";
    fs::write(&lock, original).unwrap();
    let report = json_success(h.run_nfu(&["init", "--json"]));
    assert_eq!(report["createdLock"], false);
    assert_eq!(fs::read(&lock).unwrap(), original);

    fs::write(&lock, [0xff, 0xfe]).unwrap();
    let report = json_success(h.run_nfu(&["init", "--force", "--json"]));
    assert_eq!(report["createdLock"], true);
    assert_eq!(lock_json(&h), empty_lock());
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
    let report = json_success(h.run_nfu(&["init", "--force", "--target", "home", "--json"]));
    assert_eq!(report["attr"], "homeConfigurations.home");
    h.set_state("show-error", "1");
    let report = json_success(h.run_nfu(&["init", "--force", "--target", "fallback", "--json"]));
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

    let report = json_success(h.run_nfu(&[
        "init",
        "--force",
        "--target",
        "user@host",
        "--mode",
        "explicit",
        "--json",
    ]));
    assert_eq!(report["target"], "user@host");
    assert_eq!(report["type"], "home-manager");
    assert_eq!(report["attr"], "homeConfigurations.\"user@host\"");
    assert!(report["discoveryWarning"].is_null());

    for (mask, mode) in [("022", 0o644), ("077", 0o600)] {
        fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
        let mut command = h.command("sh");
        command.args([
            "-c",
            r#"umask "$1" && exec "$2" init --target user@host --mode explicit"#,
            "sh",
            mask,
            env!("CARGO_BIN_EXE_nfu"),
        ]);
        let steps = success(command.output().unwrap());
        assert_has(
            &steps,
            &[
                "in the call of homeManagerConfiguration",
                "extraSpecialArgs = { inherit inputs; };",
                "inputs.nfu.homeManagerModules.default",
                "inputs.nfu.lib.mkOverlay",
                r#"target = "user@host";"#,
            ],
        );
        assert!(!steps.contains("applyOverlay"), "{steps}");
        let actual = fs::metadata(h.repo_dir.join("nfu.lock"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(actual & 0o777, mode, "nfu.lock under umask {mask}");
    }
}

#[test]
fn init_force_rejects_non_regular_locks() {
    reject_non_regular_files(&["init", "--force", "--json"], &["nfu.lock", "flake.lock"]);
}

#[test]
fn init_respects_run_lock_and_status_rejects_an_empty_input() {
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
    fs::write(
        h.repo_dir.join("nfu.lock"),
        r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"source":"input","input":"","detail":"","reason":"cache-miss"}}}}}"#,
    )
    .unwrap();
    let out = h.run_nfu(&["status"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("non-empty 'input'"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn init_with_attr_prints_an_entry_that_update_and_build_accept() {
    let h = TestHarness::new("init-flake-attr");
    let attr = "packages.x86_64-linux.default";
    fs::write(
        h.repo_dir.join("flake.nix"),
        "{ outputs = _: { packages.x86_64-linux.default = {}; }; }\n",
    )
    .unwrap();
    let existing_lock = h.read_nfu_lock();
    failure(
        h.run_nfu(&["init", "--attr", attr, "--mode", "auto", "--force"]),
        2,
    );
    failure(
        h.run_nfu(&["init", "--pkgs-attr", "packages.x86_64-linux", "--force"]),
        2,
    );
    assert_eq!(h.read_nfu_lock(), existing_lock);

    fs::remove_file(h.repo_dir.join("nfu.lock")).unwrap();
    let default = json_success(h.run_nfu(&["init", "--attr", attr, "--json"]));
    assert_eq!(default["target"], "default");
    assert_eq!(default["type"], "flake-attr");
    assert_eq!(default["attr"], attr);
    assert!(h.repo_dir.join("nfu.lock").is_file());
    let steps = success(h.run_nfu(&["init", "--attr", attr]));
    assert_has(
        &steps,
        &[
            "nfu.targets.default = {",
            r#"attr = "packages.x86_64-linux.default";"#,
            "set pkgsAttr",
            "git add flake.nix nfu.lock",
        ],
    );
    assert!(!steps.contains("pkgsAttr ="), "{steps}");
    assert!(!steps.contains("inputs.nfu"), "{steps}");

    // The printed entry, as the fake `nix` reads the output.
    fs::write(
        h.repo_dir.join("flake.nix"),
        flake_nix(&serde_json::json!({"targets": {"default": {"attr": attr}}})),
    )
    .unwrap();
    h.clear_state("nix-calls");
    assert!(json_success(h.run_nfu(&["update", "--json"]))["targets"]["default"].is_object());
    assert_eq!(
        json_success(h.run_nfu(&["build", "--json"]))["outPaths"],
        serde_json::json!([FIXTURE_OUT_PATH])
    );
    let calls = nix_calls(&h);
    let target = format!(".#{attr}");
    assert_eq!(target_realizations(&calls, &target), 1, "{calls:?}");
    // `checks` is on for a target that is no host.
    assert!(
        calls.iter().any(|call| call.starts_with("flake check")),
        "{calls:?}"
    );
    assert!(
        calls.iter().all(|call| !call.contains("discoverExplicit")
            && !call.contains(".pkgs.")
            && (!call.starts_with("build ") || call.contains(&target))),
        "{calls:?}"
    );

    let args = [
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
    ];
    let app = json_success(h.run_nfu(&[&args[..], &["--json"]].concat()));
    assert_eq!(app["target"], "app");
    assert_eq!(app["type"], "flake-attr");
    assert_eq!(app["attr"], attr);
    let steps = success(h.run_nfu(&args));
    assert_has(
        &steps,
        &[
            "nfu.targets.app = {",
            r#"pkgsAttr = "packages.x86_64-linux";"#,
            "packages.include = [ ];",
            "inputs.nfu.lib.mkOverlay",
            r#"target = "app";"#,
        ],
    );
}
