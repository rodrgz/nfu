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

struct ATermCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ATermCursor<'a> {
    fn new(content: &'a str) -> Self {
        Self {
            bytes: content.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect_bytes(&mut self, prefix: &[u8]) -> Option<()> {
        self.skip_ws();
        let rest = self.bytes.get(self.pos..)?;
        if rest.starts_with(prefix) {
            self.pos += prefix.len();
            Some(())
        } else {
            None
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Option<()> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        self.expect_byte(b'"')?;
        let mut out = Vec::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        _ => return None,
                    }
                }
                other => out.push(other),
            }
        }
        None
    }

    fn skip_string(&mut self) -> Option<()> {
        self.expect_byte(b'"')?;
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Some(()),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    if !matches!(esc, b'"' | b'\\' | b'n' | b'r' | b't') {
                        return None;
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn parse_list<T>(
        &mut self,
        mut parse_item: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        self.expect_byte(b'[')?;
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(items);
        }
        loop {
            items.push(parse_item(self)?);
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(items);
                }
                _ => return None,
            }
        }
    }
}

/// Parses the `inputDrvs` paths from a Nix ATerm `Derive(...)` file.
///
/// Returns `None` for non-`Derive(...)` formats (such as `DrvWithVersion`) or
/// malformed contents so callers can fall back conservatively.
pub(crate) fn parse_drv_input_drvs(content: &str) -> Option<Vec<String>> {
    let mut cur = ATermCursor::new(content);
    cur.expect_bytes(b"Derive(")?;
    // Skip `[outputs]`: list of 4-tuples `(id, path, hashAlgo, hash)`.
    cur.parse_list(|c| {
        c.expect_byte(b'(')?;
        c.skip_string()?;
        c.expect_byte(b',')?;
        c.skip_string()?;
        c.expect_byte(b',')?;
        c.skip_string()?;
        c.expect_byte(b',')?;
        c.skip_string()?;
        c.expect_byte(b')')
    })?;
    cur.expect_byte(b',')?;

    // Parse `[inputDrvs]`: list of 2-tuples `(drvPath, [outputs])`.
    let input_drvs = cur.parse_list(|c| {
        c.expect_byte(b'(')?;
        let path = c.parse_string()?;
        c.expect_byte(b',')?;
        c.parse_list(ATermCursor::skip_string)?;
        c.expect_byte(b')')?;
        Some(path)
    })?;
    cur.expect_byte(b',')?;
    Some(input_drvs)
}

/// Returns the subset of `package_drvs` that transitively reach any derivation
/// in `non_trivial_drvs`, or cannot be proven disjoint.
pub(crate) fn affected_package_drvs(
    package_drvs: &[String],
    non_trivial_drvs: &[String],
) -> HashSet<String> {
    if non_trivial_drvs.is_empty() {
        return HashSet::new();
    }
    let targets: HashSet<&str> = non_trivial_drvs.iter().map(String::as_str).collect();
    let mut memo: HashMap<String, Option<bool>> = HashMap::new();
    let mut affected = HashSet::new();

    for drv_path in package_drvs {
        if drv_path.is_empty() || drv_reaches_any(drv_path, &targets, &mut memo) != Some(false) {
            affected.insert(drv_path.clone());
        }
    }
    affected
}

struct DfsFrame {
    node: String,
    children: Vec<String>,
    next_idx: usize,
    has_unknown: bool,
}

fn drv_reaches_any(
    root: &str,
    targets: &HashSet<&str>,
    memo: &mut HashMap<String, Option<bool>>,
) -> Option<bool> {
    if targets.contains(root) {
        return Some(true);
    }
    if let Some(&cached) = memo.get(root) {
        return cached;
    }

    let mut visiting: HashSet<String> = HashSet::new();
    let mut stack: Vec<DfsFrame> = Vec::new();
    let Some(root_children) = fs::read_to_string(root)
        .ok()
        .and_then(|c| parse_drv_input_drvs(&c))
    else {
        memo.insert(root.to_owned(), None);
        return None;
    };
    visiting.insert(root.to_owned());
    stack.push(DfsFrame {
        node: root.to_owned(),
        children: root_children,
        next_idx: 0,
        has_unknown: false,
    });

    let mut root_result = None;
    while let Some(top) = stack.last_mut() {
        if top.next_idx < top.children.len() {
            let child = top.children[top.next_idx].clone();
            top.next_idx += 1;

            if targets.contains(child.as_str()) {
                propagate_true(&mut stack, &mut visiting, memo);
                root_result = Some(true);
                continue;
            }
            if let Some(&cached) = memo.get(&child) {
                match cached {
                    Some(true) => {
                        propagate_true(&mut stack, &mut visiting, memo);
                        root_result = Some(true);
                    }
                    Some(false) => {}
                    None => top.has_unknown = true,
                }
                continue;
            }
            if visiting.contains(&child) {
                top.has_unknown = true;
                continue;
            }
            let Some(children) = fs::read_to_string(&child)
                .ok()
                .and_then(|c| parse_drv_input_drvs(&c))
            else {
                memo.insert(child, None);
                top.has_unknown = true;
                continue;
            };
            visiting.insert(child.clone());
            stack.push(DfsFrame {
                node: child,
                children,
                next_idx: 0,
                has_unknown: false,
            });
        } else {
            let Some(finished) = stack.pop() else {
                break;
            };
            visiting.remove(&finished.node);
            let outcome = if finished.has_unknown {
                None
            } else {
                Some(false)
            };
            memo.insert(finished.node, outcome);
            if stack.is_empty() {
                root_result = outcome;
            } else if outcome.is_none()
                && let Some(parent) = stack.last_mut()
            {
                parent.has_unknown = true;
            }
        }
    }

    root_result
}

fn propagate_true(
    stack: &mut Vec<DfsFrame>,
    visiting: &mut HashSet<String>,
    memo: &mut HashMap<String, Option<bool>>,
) {
    while let Some(frame) = stack.pop() {
        visiting.remove(&frame.node);
        memo.insert(frame.node, Some(true));
    }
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
    fn parses_aterm_input_drvs_and_rejects_unsupported_formats() {
        let sample = r#"Derive([("out","/nix/store/abc-out","",""),("doc","/nix/store/def-doc","sha256","00")],[("/nix/store/111-a.drv",["out"]),("/nix/store/222-\"quoted\"\\b.drv",["out","dev"])],["/nix/store/src"],"x86_64-linux","/bin/sh",[],[])"#;
        assert_eq!(
            parse_drv_input_drvs(sample),
            Some(vec![
                "/nix/store/111-a.drv".to_string(),
                "/nix/store/222-\"quoted\"\\b.drv".to_string(),
            ])
        );
        assert_eq!(
            parse_drv_input_drvs(r#"Derive([],[],[],"builtin","builtin:fetchurl",[],[])"#),
            Some(Vec::new())
        );
        assert_eq!(
            parse_drv_input_drvs(r#"DrvWithVersion([],[],[],"x86_64-linux","/bin/sh",[],[])"#),
            None
        );
        assert_eq!(
            parse_drv_input_drvs("Derive([(\"out\",\"unterminated"),
            None
        );
        assert_eq!(
            parse_drv_input_drvs(r#"Derive([],[("/nix/store/\x",["out"])])"#),
            None
        );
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
        let cyc_a = dir.path().join("cyc-a.drv");
        let cyc_b = dir.path().join("cyc-b.drv");
        write_drv("cyc-a.drv", &[&cyc_b]);
        write_drv("cyc-b.drv", &[&cyc_a]);

        let package_drvs = vec![
            diamond_clean.to_string_lossy().into_owned(),
            wrapper.to_string_lossy().into_owned(),
            with_missing.to_string_lossy().into_owned(),
            cyc_a.to_string_lossy().into_owned(),
            String::new(),
        ];
        let non_trivial = vec![bad_leaf.to_string_lossy().into_owned()];
        let affected = affected_package_drvs(&package_drvs, &non_trivial);

        assert!(!affected.contains(diamond_clean.to_str().unwrap()));
        assert!(affected.contains(wrapper.to_str().unwrap()));
        assert!(affected.contains(with_missing.to_str().unwrap()));
        assert!(affected.contains(cyc_a.to_str().unwrap()));
        assert!(affected.contains(""));
    }
}
