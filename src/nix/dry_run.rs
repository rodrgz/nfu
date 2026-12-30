use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::resolution::DryRunPlan;

use super::{contains_ascii_ci, ends_with_ascii_ci, starts_with_ascii_ci};

pub(crate) fn parse_dry_run_output(stderr: &str) -> DryRunPlan {
    enum Section {
        None,
        Build,
        Fetch,
    }

    let mut plan = DryRunPlan {
        will_be_built: Vec::new(),
        will_be_fetched: Vec::new(),
        output_paths: None,
        raw_stderr: stderr.to_string(),
    };
    let mut section = Section::None;

    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            section = Section::None;
            continue;
        }
        if ends_with_ascii_ci(trimmed, "will be built:")
            && (starts_with_ascii_ci(trimmed, "this derivation ")
                || starts_with_ascii_ci(trimmed, "these "))
        {
            section = Section::Build;
            continue;
        }
        if contains_ascii_ci(trimmed, "will be fetched")
            && (starts_with_ascii_ci(trimmed, "this path ")
                || starts_with_ascii_ci(trimmed, "these "))
        {
            section = Section::Fetch;
            continue;
        }

        if line.starts_with(' ') || line.starts_with('\t') {
            match section {
                Section::Build => plan.will_be_built.push(trimmed.to_string()),
                Section::Fetch => plan.will_be_fetched.push(trimmed.to_string()),
                Section::None => {}
            }
        } else {
            section = Section::None;
        }
    }
    plan
}

pub(super) fn requested_output_paths(stdout: &str) -> Option<Vec<String>> {
    let items: Vec<Value> = serde_json::from_str(stdout).ok()?;
    let mut paths = Vec::new();
    for item in &items {
        for output in item.get("outputs")?.as_object()?.values() {
            let path = output.as_str()?;
            if !Path::new(path).is_absolute() {
                return None;
            }
            paths.push(path.to_owned());
        }
    }
    paths.sort_unstable();
    paths.dedup();
    (!paths.is_empty()).then_some(paths)
}

pub(crate) fn is_trivial_local_drv(drv_path: &str) -> bool {
    let Ok(content) = fs::read_to_string(drv_path) else {
        return false;
    };
    is_trivial_local_drv_content(&content)
}

pub(crate) fn is_trivial_local_drv_content(content: &str) -> bool {
    content.contains("(\"preferLocalBuild\",\"1\")")
        || content.contains("(\"allowSubstitutes\",\"\")")
        || content.contains("(\"allowSubstitutes\",\"0\")")
        || content.contains("\\\"preferLocalBuild\\\":true")
        || content.contains("\\\"allowSubstitutes\\\":false")
}

/// The derivations that a `.drv` file takes as inputs, which it lists as
/// `("/nix/store/….drv",["out",…])`. Store paths need no escapes.
fn input_drvs(path: &str) -> Option<Vec<String>> {
    let content = fs::read_to_string(path).ok()?;
    // `None` for the other formats of Nix, such as `DrvWithVersion(`, and for
    // a file that was cut off.
    let body = content.strip_prefix("Derive(")?.strip_suffix(')')?;
    Some(
        body.split("(\"")
            .filter_map(|entry| entry.split_once("\",["))
            .filter(|(input, _)| input.ends_with(".drv"))
            .map(|(input, _)| input.to_owned())
            .collect(),
    )
}

/// The `package_drvs` that need one of `non_trivial_drvs`, or whose inputs
/// cannot all be read.
pub(crate) fn affected_package_drvs(
    package_drvs: &[String],
    non_trivial_drvs: &[String],
) -> HashSet<String> {
    let targets: HashSet<&str> = non_trivial_drvs.iter().map(String::as_str).collect();
    let mut inputs = HashMap::new();
    package_drvs
        .iter()
        .filter(|drv| !targets.is_empty() && reaches_any(drv, &targets, &mut inputs))
        .cloned()
        .collect()
}

fn reaches_any(
    root: &str,
    targets: &HashSet<&str>,
    inputs: &mut HashMap<String, Option<Vec<String>>>,
) -> bool {
    let mut seen = HashSet::new();
    let mut queue = vec![root.to_owned()];
    while let Some(drv) = queue.pop() {
        if targets.contains(drv.as_str()) {
            return true;
        }
        if !seen.insert(drv.clone()) {
            continue;
        }
        match inputs.entry(drv).or_insert_with_key(|drv| input_drvs(drv)) {
            Some(children) => queue.extend(children.iter().cloned()),
            None => return true,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_build_and_fetch_sections() {
        let stderr = "\
these 2 derivations will be built:
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-python3.13-pykeepass-4.2.0.drv
  /nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-qutebrowser-3.7.0.drv
these 1 paths will be fetched (1.2 MiB download, 5.0 MiB unpacked):
  /nix/store/cccccccccccccccccccccccccccccccc-foo
";
        let plan = parse_dry_run_output(stderr);
        assert_eq!(plan.will_be_built.len(), 2);
        assert_eq!(plan.will_be_fetched.len(), 1);
    }

    #[test]
    fn detects_trivial_local_derivations() {
        assert!(is_trivial_local_drv_content(
            r#"Derive([],[],[],"x86_64-linux","/bin/sh",[], [("allowSubstitutes",""),("preferLocalBuild","1")])"#
        ));
        assert!(is_trivial_local_drv_content(
            r#"Derive([],[],[],"x86_64-linux","/bin/sh",[], [("__json","{\"allowSubstitutes\":false,\"preferLocalBuild\":true}")])"#
        ));
        assert!(!is_trivial_local_drv_content(
            r#"Derive([],[],[],"x86_64-linux","/bin/sh",[], [("name","hello-2.12")])"#
        ));
    }

    #[test]
    fn affected_package_drvs_isolates_clean_packages_and_stays_conservative_on_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let write_drv = |name: &str, deps: &[&std::path::Path]| {
            let path = dir.path().join(name);
            let inputs = deps
                .iter()
                .map(|dep| format!(r#"("{}",["out"])"#, dep.display()))
                .collect::<Vec<_>>()
                .join(",");
            let content = format!(
                r#"Derive([("out","/nix/store/out-{name}","","")],[{inputs}],[],"x86_64-linux","/bin/sh",[],[])"#
            );
            fs::write(&path, content).unwrap();
            path
        };

        let shared_clean = write_drv("shared-clean.drv", &[]);
        let bad_leaf = write_drv("bad-leaf.drv", &[]);
        let wrapper = write_drv("wrapper.drv", &[&shared_clean, &bad_leaf]);
        let clean_pkg = write_drv("clean-pkg.drv", &[&shared_clean]);
        let diamond_clean = write_drv("diamond-clean.drv", &[&clean_pkg, &shared_clean]);
        let missing_dep = dir.path().join("missing.drv");
        let with_missing = write_drv("with-missing.drv", &[&missing_dep]);

        let newer_format = dir.path().join("newer-format.drv");
        fs::write(&newer_format, r#"DrvWithVersion("xp-dyn-drv",[],[],[])"#).unwrap();
        let cut_off = dir.path().join("cut-off.drv");
        fs::write(
            &cut_off,
            r#"Derive([("out","/nix/store/out","","")],[("/nix"#,
        )
        .unwrap();

        let package_drvs = vec![
            diamond_clean.to_string_lossy().into_owned(),
            wrapper.to_string_lossy().into_owned(),
            with_missing.to_string_lossy().into_owned(),
            newer_format.to_string_lossy().into_owned(),
            cut_off.to_string_lossy().into_owned(),
            String::new(),
        ];
        let non_trivial = vec![bad_leaf.to_string_lossy().into_owned()];
        let affected = affected_package_drvs(&package_drvs, &non_trivial);

        assert!(!affected.contains(diamond_clean.to_str().unwrap()));
        assert!(affected.contains(wrapper.to_str().unwrap()));
        assert!(affected.contains(with_missing.to_str().unwrap()));
        assert!(affected.contains(newer_format.to_str().unwrap()));
        assert!(affected.contains(cut_off.to_str().unwrap()));
        assert!(affected.contains(""));
    }
}
