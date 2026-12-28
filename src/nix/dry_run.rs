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
}
