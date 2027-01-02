//! Edits of the configuration while `update` runs.

use std::fs;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use super::harness::{
    READ_OUTPUTS, TestHarness, flake_nix, history_path, json_failure, json_success,
    leave_policy_to_the_module, module_spec, nix_calls, read_output, set_in_entry, success,
};
use super::workspace::blocked_worktree;

/// The read of the `nfu` output that chooses what the update resolves. An edit
/// at it happens after nfu copied the tracked files.
const DURING_UPDATE: usize = 1;
/// The read that checks the first edit.
const DURING_CHECK: usize = 2;

const TARGET_CHANGED: &str =
    "the configuration or policy of target 'host' changed concurrently during the update";
const UNCHECKED: &str = "tracked files changed concurrently during the update, and nfu could not \
                         check whether the policy changed; nothing was written; run `nfu update` \
                         again: ";
const UNCHANGED: &str =
    "The concurrent edit left the configuration and policy of the updated targets unchanged.";

const SECRET_ORDER: &str = "cache:https://alice:MARKER@cache.example.org";

/// A harness whose update would change both locks, with a second tracked file.
fn harness(name: &str) -> TestHarness {
    let h = TestHarness::new(name);
    fs::write(h.repo_dir.join("other.nix"), "{ }\n").unwrap();
    commit(&h);
    h.set_next_flake_lock("rev-prepared", "sha256-prepared=", "other-prepared");
    h
}

/// A harness whose policy comes from a module, set in another tracked file.
fn module_harness(name: &str) -> TestHarness {
    let h = harness(name);
    leave_policy_to_the_module(&h);
    fs::write(h.repo_dir.join("module-spec.json"), spec(|_| {})).unwrap();
    commit(&h);
    h
}

fn commit(h: &TestHarness) {
    h.git(&["add", "-A"]);
    h.git(&["commit", "-m", "test: fixture"]);
}

fn spec(edit: impl FnOnce(&mut Value)) -> String {
    let mut spec = module_spec();
    spec["packages"]["include"] = json!(["qutebrowser"]);
    edit(&mut spec);
    spec.to_string()
}

/// flake.nix of the checkout with `edit` made to its `nfu` output.
fn edited_flake(h: &TestHarness, edit: impl FnOnce(&mut Value)) -> String {
    let mut output = read_output(h);
    edit(&mut output);
    flake_nix(&output)
}

fn commented_flake(h: &TestHarness) -> String {
    let flake = fs::read_to_string(h.repo_dir.join("flake.nix")).unwrap();
    format!("# A comment.\n{flake}")
}

/// Writes `content` to `file` in the checkout when the next run reads the `nfu`
/// output for the `read`th time.
fn edit_at_read(h: &TestHarness, read: usize, file: &str, content: &str) {
    let dir = h.state_dir.join(format!("edit-at-read-{read}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(file), content).unwrap();
}

fn locks(h: &TestHarness) -> (String, String) {
    (h.read_flake_lock(), h.read_nfu_lock())
}

/// Runs `update` and checks that it fails and writes nothing.
fn rejected(h: &TestHarness, args: &[&str], code: i32) -> String {
    h.clear_state("nix-calls");
    let before = locks(h);
    let stderr = json_failure(h.run_nfu(args), code);
    assert_eq!(locks(h), before, "{stderr}");
    assert!(!history_path(h).exists());
    assert!(!stderr.contains("MARKER"), "{stderr}");
    stderr
}

/// Runs `update` and checks that it writes the prepared locks.
fn published(h: &TestHarness, args: &[&str]) -> Value {
    h.clear_state("nix-calls");
    let report = json_success(h.run_nfu(args));
    assert_eq!(report["phase"], "prepared", "{report}");
    assert!(h.read_flake_lock().contains("rev-prepared"));
    report
}

fn output_reads(h: &TestHarness) -> usize {
    nix_calls(h)
        .iter()
        .filter(|call| *call == READ_OUTPUTS)
        .count()
}

#[test]
fn a_module_policy_edit_in_another_file_aborts() {
    for (name, edited) in [
        (
            "fallback",
            spec(|spec| spec["fallback"]["enable"] = false.into()),
        ),
        (
            "packages",
            spec(|spec| spec["packages"]["include"] = json!(["qutebrowser", "firefox"])),
        ),
        (
            "build-command",
            spec(|spec| spec["buildCommand"] = "nom".into()),
        ),
    ] {
        let h = module_harness(name);
        edit_at_read(&h, DURING_UPDATE, "module-spec.json", &edited);
        let stderr = rejected(&h, &["update", "--json"], 1);
        assert!(
            stderr.contains(TARGET_CHANGED)
                && stderr.contains("nothing was written; run `nfu update` again"),
            "{name}: {stderr}"
        );
    }
}

#[test]
fn an_edit_of_the_entry_of_a_target_aborts() {
    for (key, value) in [
        ("attr", json!("nixosConfigurations.other")),
        ("pkgsAttr", json!("legacyPackages.x86_64-linux")),
        ("checks", json!(false)),
        ("inputs/secondary", Value::Null),
        ("packages/include", json!(["qutebrowser", "firefox"])),
        ("fallback/order", json!(["primary", SECRET_ORDER])),
    ] {
        let h = harness("entry-edit");
        let edited = edited_flake(&h, |output| {
            let mut here = &mut output["targets"]["host"];
            for part in key.split('/') {
                here = &mut here[part];
            }
            *here = value;
        });
        edit_at_read(&h, DURING_UPDATE, "flake.nix", &edited);
        let stderr = rejected(&h, &["update", "--json"], 1);
        assert!(stderr.contains(TARGET_CHANGED), "{key}: {stderr}");
    }
}

fn add_laptop(output: &mut Value) {
    let mut laptop = output["targets"]["host"].clone();
    laptop["attr"] = "nixosConfigurations.laptop".into();
    output["targets"]["laptop"] = laptop;
}

#[test]
fn an_added_target_aborts_only_a_run_of_all_targets() {
    let h = harness("target-added");
    let edited = edited_flake(&h, add_laptop);
    edit_at_read(&h, DURING_UPDATE, "flake.nix", &edited);
    let stderr = rejected(&h, &["update", "--json"], 1);
    assert!(
        stderr.contains(
            "the targets of the `nfu` output changed concurrently during the update \
             (added: laptop); nothing was written; run `nfu update` again"
        ),
        "{stderr}"
    );

    let h = harness("target-added-elsewhere");
    let edited = edited_flake(&h, add_laptop);
    edit_at_read(&h, DURING_UPDATE, "flake.nix", &edited);
    published(&h, &["update", "--target", "host", "--json"]);
    assert_eq!(output_reads(&h), 2);
}

#[test]
fn other_targets_matter_only_to_a_run_of_all_targets() {
    let with_laptop = |name: &str| {
        let h = harness(name);
        fs::write(h.repo_dir.join("flake.nix"), edited_flake(&h, add_laptop)).unwrap();
        commit(&h);
        h
    };
    let remove_laptop = |h: &TestHarness| {
        edited_flake(h, |output| {
            output["targets"].as_object_mut().unwrap().remove("laptop");
        })
    };

    let h = with_laptop("target-removed");
    edit_at_read(&h, DURING_UPDATE, "flake.nix", &remove_laptop(&h));
    let stderr = rejected(&h, &["update", "--json"], 1);
    assert!(stderr.contains("(removed: laptop)"), "{stderr}");

    let h = with_laptop("own-target-removed");
    edit_at_read(&h, DURING_UPDATE, "flake.nix", &remove_laptop(&h));
    let stderr = rejected(&h, &["update", "--target", "laptop", "--json"], 1);
    assert!(
        stderr.contains("target 'laptop' changed concurrently"),
        "{stderr}"
    );

    let h = with_laptop("other-target-edited");
    let edited = edited_flake(&h, |output| {
        output["targets"]["laptop"]["fallback"]["enable"] = false.into();
    });
    edit_at_read(&h, DURING_UPDATE, "flake.nix", &edited);
    published(&h, &["update", "--target", "host", "--json"]);
}

#[test]
fn unrelated_edits_are_published() {
    for file in ["flake.nix", "other.nix", "module-spec.json"] {
        let h = module_harness("unrelated-edit");
        let content = match file {
            "flake.nix" => commented_flake(&h),
            "other.nix" => "# A comment.\n{ }\n".to_owned(),
            // The same policy, written differently.
            _ => format!("{}\n\n", spec(|_| {})),
        };
        edit_at_read(&h, DURING_UPDATE, file, &content);
        let report = published(&h, &["update", "--json"]);
        assert_eq!(report["previewReused"], false);
        assert_eq!(output_reads(&h), 2, "{file}");
        assert_eq!(
            fs::read_to_string(h.repo_dir.join(file)).unwrap(),
            content,
            "{file}"
        );
    }
    let h = harness("unrelated-edit-verbose");
    edit_at_read(&h, DURING_UPDATE, "other.nix", "# A comment.\n{ }\n");
    let out = h.run_nfu(&["update", "-v"]);
    let stderr = String::from_utf8(out.stderr.clone()).unwrap();
    success(out);
    assert!(stderr.contains(UNCHANGED), "{stderr}");
}

#[test]
fn only_an_edit_costs_further_nix_calls() {
    let h = harness("no-edit");
    published(&h, &["update", "--json"]);
    let unedited = nix_calls(&h);
    assert_eq!(output_reads(&h), 1);

    let h = harness("one-edit");
    edit_at_read(&h, DURING_UPDATE, "other.nix", "# A comment.\n{ }\n");
    published(&h, &["update", "--json"]);
    // The policy that the run used, and the output and policy of the new files.
    assert_eq!(nix_calls(&h).len(), unedited.len() + 3, "{unedited:?}");
}

#[test]
fn an_edit_that_cannot_be_checked_aborts() {
    let relock = "error: flake requires lock file changes but they're not allowed\n";
    let unreachable = "error: unable to download 'https://example.org/x': \
                       Couldn't resolve host name (6)\n";
    for (error, expected, code) in [
        (relock, "requires lock file changes", 1),
        (unreachable, "Couldn't resolve host name", 3),
    ] {
        let h = harness("unchecked-output");
        fs::write(h.repo_dir.join("eval-error"), "").unwrap();
        commit(&h);
        edit_at_read(&h, DURING_UPDATE, "eval-error", error);
        let stderr = rejected(&h, &["update", "--json"], code);
        assert!(
            stderr.contains(&format!(
                "{UNCHECKED}could not read the `nfu` output of flake.nix: "
            )) && stderr.contains(expected),
            "{stderr}"
        );
    }

    let h = module_harness("unchecked-policy");
    edit_at_read(&h, DURING_UPDATE, "module-spec.json", "not a policy");
    let stderr = rejected(&h, &["update", "--json"], 1);
    assert!(
        stderr.contains(&format!(
            "{UNCHECKED}could not read the policy of the target: "
        )),
        "{stderr}"
    );

    let h = harness("unchecked-config");
    let edited = edited_flake(&h, |output| output["targets"]["host"]["typo"] = true.into());
    edit_at_read(&h, DURING_UPDATE, "flake.nix", &edited);
    let stderr = rejected(&h, &["update", "--json"], 1);
    assert!(
        stderr.contains(UNCHECKED) && stderr.contains("unknown key nfu.targets.host.typo"),
        "{stderr}"
    );
}

#[test]
fn an_edit_during_the_check_is_checked_too() {
    let h = harness("second-edit");
    edit_at_read(&h, DURING_UPDATE, "other.nix", "# A comment.\n{ }\n");
    let edited = edited_flake(&h, |output| {
        output["targets"]["host"]["fallback"]["enable"] = false.into();
    });
    edit_at_read(&h, DURING_CHECK, "flake.nix", &edited);
    let stderr = rejected(&h, &["update", "--json"], 1);
    assert!(stderr.contains(TARGET_CHANGED), "{stderr}");
    assert_eq!(output_reads(&h), 3);

    let h = harness("second-unrelated-edit");
    edit_at_read(&h, DURING_UPDATE, "other.nix", "# A comment.\n{ }\n");
    edit_at_read(&h, DURING_CHECK, "flake.nix", &commented_flake(&h));
    published(&h, &["update", "--json"]);
    assert_eq!(output_reads(&h), 3);
}

#[test]
fn an_edit_while_a_preview_is_published_is_checked() {
    // A policy with credentials is not saved with the preview.
    for order in ["secondary", SECRET_ORDER] {
        let prepared = |name: &str| {
            let h = harness(name);
            set_in_entry(&h, "fallback/order", json!(["primary", order]));
            commit(&h);
            success(h.run_nfu(&["update", "--dry-run"]));
            h
        };

        let h = prepared("preview-policy-edit");
        let edited = edited_flake(&h, |output| {
            output["targets"]["host"]["fallback"]["enable"] = false.into();
        });
        edit_at_read(&h, DURING_UPDATE, "flake.nix", &edited);
        let stderr = rejected(&h, &["update", "--json"], 1);
        assert!(stderr.contains(TARGET_CHANGED), "{stderr}");

        let h = prepared("preview-unrelated-edit");
        edit_at_read(&h, DURING_UPDATE, "other.nix", "# A comment.\n{ }\n");
        let report = published(&h, &["update", "--json"]);
        assert_eq!(report["previewReused"], true, "{report}");
        assert_eq!(output_reads(&h), 2);
    }
}

#[test]
fn an_interrupted_check_stays_an_interrupt() {
    let h = harness("interrupted-check");
    edit_at_read(&h, DURING_UPDATE, "other.nix", "# A comment.\n{ }\n");
    h.set_state(&format!("block-at-read-{DURING_CHECK}"), "1");
    let before = locks(&h);
    let mut child = h
        .nfu_command(&["update", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    blocked_worktree(&h, &mut child);
    assert!(
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let stderr = json_failure(child.wait_with_output().unwrap(), 130);
    assert!(
        stderr.contains("interrupt") && !stderr.contains("concurrently"),
        "{stderr}"
    );
    assert_eq!(locks(&h), before);
    assert!(
        !h.git(&["worktree", "list", "--porcelain"])
            .contains("nfu-worktree-")
    );
}
