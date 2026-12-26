use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::flake_lock::LockedSource;
use super::{LockfileError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverrideReason {
    CacheMiss,
    #[default]
    BuildFailure,
    EvalFailure,
}

impl OverrideReason {
    pub fn display_label(&self) -> &'static str {
        match self {
            Self::CacheMiss => "Cache miss",
            Self::BuildFailure => "Build failure",
            Self::EvalFailure => "Eval failure",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source")]
pub enum OverrideSource {
    #[serde(rename = "input")]
    Input { input: String },
    #[serde(rename = "release")]
    Release { locked: LockedSource },
    #[serde(rename = "last-known-good")]
    LastKnownGood {
        locked: LockedSource,
        #[serde(
            rename = "approvedCommit",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        approved_commit: Option<String>,
    },
}

impl OverrideSource {
    pub fn display_label(&self) -> String {
        match self {
            Self::Input { input } => input.clone(),
            Self::Release { locked } => format!("release ({})", locked.short_rev()),
            Self::LastKnownGood { locked, .. } => {
                format!("last-known-good ({})", locked.short_rev())
            }
        }
    }

    pub fn short_label(&self) -> &str {
        match self {
            Self::Input { input } => input,
            Self::Release { .. } => "release",
            Self::LastKnownGood { .. } => "last-known-good",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverrideEntry {
    #[serde(flatten)]
    pub source: OverrideSource,
    #[serde(default)]
    pub reason: OverrideReason,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_nixpkgs_rev: Option<String>,
}

impl OverrideEntry {
    pub fn semantic_eq(&self, other: &Self) -> bool {
        self.source == other.source && self.reason == other.reason && self.detail == other.detail
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NfuLock {
    version: i64,
    overrides: BTreeMap<String, OverrideEntry>,
    targets: BTreeMap<String, BTreeMap<String, OverrideEntry>>,
}

#[derive(Debug, Deserialize)]
struct RawTargetOverrides {
    #[serde(default)]
    overrides: BTreeMap<String, OverrideEntry>,
}

#[derive(Debug, Deserialize)]
struct RawNfuLock {
    #[serde(default)]
    overrides: BTreeMap<String, OverrideEntry>,
    #[serde(default)]
    targets: BTreeMap<String, RawTargetOverrides>,
    #[serde(default)]
    version: i64,
}

#[derive(Serialize)]
struct RawTargetOverridesRef<'a> {
    overrides: &'a BTreeMap<String, OverrideEntry>,
}

#[derive(Serialize)]
struct RawNfuLockRef<'a> {
    overrides: &'a BTreeMap<String, OverrideEntry>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    targets: BTreeMap<&'a str, RawTargetOverridesRef<'a>>,
    version: i64,
}

impl FromStr for NfuLock {
    type Err = LockfileError;

    fn from_str(raw: &str) -> Result<Self> {
        let parsed: RawNfuLock = serde_json::from_str(raw)?;
        let targets = parsed
            .targets
            .into_iter()
            .map(|(name, target)| (name, target.overrides))
            .collect();
        Self::new(parsed.version, parsed.overrides, targets)
    }
}

impl NfuLock {
    pub fn new(
        version: i64,
        overrides: BTreeMap<String, OverrideEntry>,
        targets: BTreeMap<String, BTreeMap<String, OverrideEntry>>,
    ) -> Result<Self> {
        if version != 1 {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: unsupported version {} (expected 1)",
                version
            )));
        }
        validate_override_entries("overrides", &overrides)?;
        for (target, entries) in &targets {
            validate_override_entries(&format!("targets.{target}.overrides"), entries)?;
        }
        Ok(Self {
            version,
            overrides,
            targets,
        })
    }

    /// A leaf and its parent cannot both be replaced by a single overlay.
    pub(crate) fn validate_paths(&self, target: &str) -> Result<()> {
        let local = self.targets.get(target);
        for path in self
            .overrides
            .keys()
            .chain(local.into_iter().flat_map(|entries| entries.keys()))
        {
            if path.split('.').any(str::is_empty) {
                return Err(LockfileError::Invalid(format!(
                    "empty component in override '{path}'"
                )));
            }
            for (index, _) in path.match_indices('.') {
                let parent = &path[..index];
                if self.overrides.contains_key(parent)
                    || local.is_some_and(|entries| entries.contains_key(parent))
                {
                    return Err(LockfileError::Invalid(format!(
                        "conflicting overrides '{parent}' and '{path}' for target '{target}'"
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn empty() -> Self {
        Self {
            version: 1,
            overrides: BTreeMap::new(),
            targets: BTreeMap::new(),
        }
    }

    pub fn global_overrides(&self) -> &BTreeMap<String, OverrideEntry> {
        &self.overrides
    }

    pub fn references_input(&self, input_name: &str) -> bool {
        self.overrides
            .values()
            .chain(self.targets.values().flat_map(BTreeMap::values))
            .any(|entry| {
                matches!(&entry.source, OverrideSource::Input { input } if input == input_name)
            })
    }

    pub fn effective_overrides(&self, target: &str) -> BTreeMap<String, OverrideEntry> {
        let mut merged = self.overrides.clone();
        if let Some(target_overrides) = self.targets.get(target) {
            for (package, entry) in target_overrides {
                merged.insert(package.clone(), entry.clone());
            }
        }
        merged
    }

    pub fn set_overrides_for_target(
        &mut self,
        target: &str,
        multi_target: bool,
        new_overrides: BTreeMap<String, OverrideEntry>,
    ) {
        if multi_target {
            // Multi-target reevaluation is zero-trust: a legacy global map must
            // never leak into a target-specific result.
            self.overrides.clear();
            if new_overrides.is_empty() {
                self.targets.remove(target);
            } else {
                self.targets.insert(target.to_string(), new_overrides);
            }
        } else {
            self.overrides = new_overrides;
            self.targets.clear();
        }
    }

    pub fn to_pretty_string(&self) -> String {
        let raw = RawNfuLockRef {
            overrides: &self.overrides,
            targets: self
                .targets
                .iter()
                .map(|(name, overrides)| (name.as_str(), RawTargetOverridesRef { overrides }))
                .collect(),
            version: self.version,
        };
        let mut output = serde_json::to_string_pretty(&raw).expect("NfuLock JSON serialization");
        output.push('\n');
        output
    }

    pub fn semantic_overrides_eq(
        old: &BTreeMap<String, OverrideEntry>,
        new: &BTreeMap<String, OverrideEntry>,
    ) -> bool {
        if old.len() != new.len() {
            return false;
        }
        old.iter().all(|(package, old_entry)| {
            new.get(package)
                .is_some_and(|new_entry| old_entry.semantic_eq(new_entry))
        })
    }
}

fn validate_override_entries(
    context: &str,
    entries: &BTreeMap<String, OverrideEntry>,
) -> Result<()> {
    for (name, entry) in entries {
        if let OverrideSource::Release { locked } = &entry.source
            && locked.rev().is_none()
        {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: release override '{name}' in '{context}' requires a locked rev"
            )));
        }
        if let OverrideSource::Input { input } = &entry.source
            && input.trim().is_empty()
        {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: override '{name}' in '{context}' with source 'input' must specify non-empty 'input'"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_override(input: &str) -> OverrideEntry {
        OverrideEntry {
            source: OverrideSource::Input {
                input: input.to_string(),
            },
            reason: OverrideReason::CacheMiss,
            detail: String::new(),
            candidate_nixpkgs_rev: None,
        }
    }

    #[test]
    fn nested_paths_conflict_only_with_ancestors_in_the_same_effective_set() {
        let entry = input_override("nixpkgs-stable");
        let mut lock = NfuLock::empty();
        lock.set_overrides_for_target(
            "lambda",
            true,
            BTreeMap::from([
                ("foo.bar".into(), entry.clone()),
                ("foo.baz".into(), entry.clone()),
            ]),
        );
        assert!(lock.validate_paths("lambda").is_ok());
        lock.set_overrides_for_target(
            "server",
            true,
            BTreeMap::from([("foo".into(), entry.clone())]),
        );
        assert!(lock.validate_paths("server").is_ok());
        lock.overrides.insert("foo".into(), entry);
        assert!(
            lock.validate_paths("lambda")
                .unwrap_err()
                .to_string()
                .contains("foo.bar")
        );
    }

    #[test]
    fn release_roundtrip_is_target_scoped_and_requires_both_pins() {
        let mut raw = serde_json::json!({
            "version": 1,
            "targets": {"lambda":{"overrides":{"browser":{
                "source": "release",
                "locked":{
                    "type":"github", "owner":"NixOS", "repo":"nixpkgs",
                    "rev":"abc123", "narHash":"sha256-abc"
                }
            }}}}
        });
        let lock: NfuLock = raw.to_string().parse().expect("valid release");
        assert!(lock.effective_overrides("server").is_empty());
        assert_eq!(
            lock.effective_overrides("lambda")["browser"]
                .source
                .display_label(),
            "release (abc123)"
        );
        assert_eq!(lock.to_pretty_string().parse::<NfuLock>().unwrap(), lock);
        for field in ["rev", "narHash"] {
            let mut invalid = raw.clone();
            invalid["targets"]["lambda"]["overrides"]["browser"]["locked"][field] =
                serde_json::Value::Null;
            assert!(invalid.to_string().parse::<NfuLock>().is_err());
        }
        raw["targets"]["lambda"]["overrides"]["browser"]["source"] = "last-known-good".into();
        assert!(raw.to_string().parse::<NfuLock>().is_ok());
    }

    #[test]
    fn roundtrip_preserves_schema() {
        let mut lock = NfuLock::empty();
        assert_eq!(
            lock.to_pretty_string(),
            "{\n  \"overrides\": {},\n  \"version\": 1\n}\n"
        );
        let mut overrides = BTreeMap::new();
        overrides.insert("qutebrowser".to_string(), input_override("nixpkgs-stable"));
        lock.set_overrides_for_target("", false, overrides);
        let reparsed = NfuLock::from_str(&lock.to_pretty_string()).expect("valid nfu.lock");
        assert_eq!(lock, reparsed);
    }

    #[test]
    fn multi_target_set_clears_global_legacy_overrides() {
        let mut global = BTreeMap::new();
        global.insert("legacy".to_string(), input_override("nixpkgs-stable"));
        let mut lock = NfuLock::new(1, global, BTreeMap::new()).expect("valid lock");
        let mut target = BTreeMap::new();
        target.insert("current".to_string(), input_override("nixpkgs-stable"));
        lock.set_overrides_for_target("lambda", true, target.clone());
        assert!(lock.global_overrides().is_empty());
        assert_eq!(lock.effective_overrides("lambda"), target);
        assert_eq!(
            NfuLock::from_str(&lock.to_pretty_string()).expect("valid multi-target nfu.lock"),
            lock
        );
    }

    #[test]
    fn invalid_version_is_rejected_by_constructor() {
        let error =
            NfuLock::new(2, BTreeMap::new(), BTreeMap::new()).expect_err("unsupported version");
        assert!(error.to_string().contains("unsupported version 2"));
    }

    #[test]
    fn empty_input_override_is_rejected() {
        for raw in [
            r#"{"version":1,"overrides":{"hello":{"source":"input","input":""}}}"#,
            r#"{"version":1,"overrides":{"hello":{"source":"input","input":"   "}}}"#,
            r#"{"version":1,"overrides":{},"targets":{"lambda":{"overrides":{"hello":{"source":"input","input":""}}}}}"#,
        ] {
            let err = NfuLock::from_str(raw).expect_err("empty input must fail");
            assert!(err.to_string().contains("non-empty 'input'"), "{err}");
        }
    }

    #[test]
    fn golden_lock_v1_fixtures_match_rust_parser() {
        use std::fs;
        use std::path::Path;

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lock-v1");
        let valid_entries: Vec<_> = fs::read_dir(root.join("valid"))
            .expect("valid fixture directory")
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        assert!(!valid_entries.is_empty());
        for path in valid_entries {
            let raw = fs::read_to_string(&path).expect("read valid fixture");
            let parsed = NfuLock::from_str(&raw)
                .unwrap_or_else(|err| panic!("valid fixture '{}' failed: {err}", path.display()));
            let reparsed = NfuLock::from_str(&parsed.to_pretty_string())
                .expect("valid fixture roundtrip");
            assert_eq!(parsed, reparsed, "roundtrip mismatch for {}", path.display());
        }

        let invalid_entries: Vec<_> = fs::read_dir(root.join("invalid"))
            .expect("invalid fixture directory")
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        assert!(!invalid_entries.is_empty());
        for path in invalid_entries {
            let raw = fs::read_to_string(&path).expect("read invalid fixture");
            assert!(
                NfuLock::from_str(&raw).is_err(),
                "invalid fixture '{}' unexpectedly parsed",
                path.display()
            );
        }
    }
}
