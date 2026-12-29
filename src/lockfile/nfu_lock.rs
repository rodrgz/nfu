use std::borrow::Cow;
use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use super::flake_lock::{ALLOWED_LOCKED_FIELDS, LockedSource};
use super::{LockfileError, Result};

const ALLOWED_ROOT_FIELDS: &[&str] = &["version", "overrides", "targets"];
const ALLOWED_TARGET_FIELDS: &[&str] = &["overrides"];
const ALLOWED_INPUT_FIELDS: &[&str] = &["input", "reason", "detail", "candidateNixpkgsRev"];
const ALLOWED_RELEASE_FIELDS: &[&str] = &["locked", "reason", "detail", "candidateNixpkgsRev"];
const ALLOWED_LKG_FIELDS: &[&str] = &[
    "locked",
    "approvedCommit",
    "reason",
    "detail",
    "candidateNixpkgsRev",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum OverrideReason {
    CacheMiss,
    #[default]
    BuildFailure,
    EvalFailure,
}

impl OverrideReason {
    pub(crate) const fn display_label(self) -> &'static str {
        match self {
            Self::CacheMiss => "Cache miss",
            Self::BuildFailure => "Build failure",
            Self::EvalFailure => "Eval failure",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "source")]
pub(crate) enum OverrideSource {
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
    pub(crate) fn display_label(&self) -> Cow<'_, str> {
        match self {
            Self::Input { input } => Cow::Borrowed(input.as_str()),
            Self::Release { locked } => Cow::Owned(format!("release ({})", locked.short_rev())),
            Self::LastKnownGood { locked, .. } => {
                Cow::Owned(format!("last-known-good ({})", locked.short_rev()))
            }
        }
    }

    pub(crate) fn short_label(&self) -> &str {
        match self {
            Self::Input { input } => input,
            Self::Release { .. } => "release",
            Self::LastKnownGood { .. } => "last-known-good",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawOverrideValue", rename_all = "camelCase")]
pub(crate) struct OverrideEntry {
    #[serde(flatten)]
    pub(crate) source: OverrideSource,
    #[serde(default)]
    pub(crate) reason: OverrideReason,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) candidate_nixpkgs_rev: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct RawOverrideValue(Value);

impl TryFrom<RawOverrideValue> for OverrideEntry {
    type Error = LockfileError;

    fn try_from(raw: RawOverrideValue) -> Result<Self> {
        parse_override_entry("override", raw.0)
    }
}

#[derive(Debug)]
struct StrictLockedSource(LockedSource);

impl<'de> Deserialize<'de> for StrictLockedSource {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = BTreeMap::<String, Value>::deserialize(deserializer)?;
        for key in raw.keys() {
            if !ALLOWED_LOCKED_FIELDS.contains(&key.as_str()) {
                return Err(serde::de::Error::custom(format!(
                    "unexpected field '{key}' in locked source"
                )));
            }
        }
        let map: Map<String, Value> = raw.into_iter().collect();
        LockedSource::from_json(&Value::Object(map))
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawInputOverride {
    input: String,
    #[serde(default)]
    reason: OverrideReason,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    candidate_nixpkgs_rev: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawReleaseOverride {
    locked: StrictLockedSource,
    #[serde(default)]
    reason: OverrideReason,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    candidate_nixpkgs_rev: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawLastKnownGoodOverride {
    locked: StrictLockedSource,
    #[serde(default)]
    approved_commit: Option<String>,
    #[serde(default)]
    reason: OverrideReason,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    candidate_nixpkgs_rev: Option<String>,
}

impl OverrideEntry {
    pub(crate) fn semantic_eq(&self, other: &Self) -> bool {
        self.source == other.source && self.reason == other.reason
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawNfuLock")]
pub(crate) struct NfuLock {
    version: u32,
    overrides: BTreeMap<String, OverrideEntry>,
    targets: BTreeMap<String, BTreeMap<String, OverrideEntry>>,
}

#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct RawNfuLock(BTreeMap<String, Value>);

#[derive(Serialize)]
struct RawTargetOverridesRef<'a> {
    overrides: &'a BTreeMap<String, OverrideEntry>,
}

#[derive(Serialize)]
struct RawNfuLockRef<'a> {
    overrides: &'a BTreeMap<String, OverrideEntry>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    targets: BTreeMap<&'a str, RawTargetOverridesRef<'a>>,
    version: u32,
}

impl TryFrom<RawNfuLock> for NfuLock {
    type Error = LockfileError;

    fn try_from(parsed: RawNfuLock) -> Result<Self> {
        parse_raw_nfu_lock(parsed.0)
    }
}

fn parse_raw_nfu_lock(mut raw: BTreeMap<String, Value>) -> Result<NfuLock> {
    for key in raw.keys() {
        if !ALLOWED_ROOT_FIELDS.contains(&key.as_str()) {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: unexpected field '{key}'"
            )));
        }
    }

    let version_value = raw
        .remove("version")
        .ok_or_else(|| LockfileError::Invalid("nfu.lock: missing 'version' (expected 1)".into()))?;
    let version: u32 = serde_json::from_value(version_value)?;

    let overrides = match raw.remove("overrides") {
        Some(value) => parse_overrides_map("overrides", value)?,
        None => BTreeMap::new(),
    };

    let targets = match raw.remove("targets") {
        Some(value) => parse_targets_map(value)?,
        None => BTreeMap::new(),
    };

    NfuLock::new(version, overrides, targets)
}

fn parse_targets_map(value: Value) -> Result<BTreeMap<String, BTreeMap<String, OverrideEntry>>> {
    let Value::Object(targets_obj) = value else {
        return Err(LockfileError::Invalid(
            "nfu.lock: 'targets' must be an object".into(),
        ));
    };
    let mut targets = BTreeMap::new();
    for (target_name, target_value) in targets_obj {
        let Value::Object(mut target_obj) = target_value else {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: target '{target_name}' must be an object"
            )));
        };
        for key in target_obj.keys() {
            if !ALLOWED_TARGET_FIELDS.contains(&key.as_str()) {
                return Err(LockfileError::Invalid(format!(
                    "nfu.lock: unexpected field 'targets.{target_name}.{key}'"
                )));
            }
        }
        let overrides = match target_obj.remove("overrides") {
            Some(ov_val) => {
                parse_overrides_map(&format!("targets.{target_name}.overrides"), ov_val)?
            }
            None => BTreeMap::new(),
        };
        targets.insert(target_name, overrides);
    }
    Ok(targets)
}

fn parse_overrides_map(context: &str, value: Value) -> Result<BTreeMap<String, OverrideEntry>> {
    let Value::Object(overrides_obj) = value else {
        return Err(LockfileError::Invalid(format!(
            "nfu.lock: '{context}' must be an object"
        )));
    };
    let mut entries = BTreeMap::new();
    for (name, entry_val) in overrides_obj {
        let entry = parse_override_entry(&format!("{context}.{name}"), entry_val)?;
        entries.insert(name, entry);
    }
    Ok(entries)
}

fn reject_unknown_keys(path: &str, obj: &Map<String, Value>, allowed: &[&str]) -> Result<()> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: unexpected field '{path}.{key}'"
            )));
        }
    }
    Ok(())
}

fn validate_strict_locked_keys(path: &str, locked: Option<&Value>) -> Result<()> {
    if let Some(Value::Object(locked_obj)) = locked {
        reject_unknown_keys(path, locked_obj, ALLOWED_LOCKED_FIELDS)?;
    }
    Ok(())
}

fn parse_override_entry(path: &str, value: Value) -> Result<OverrideEntry> {
    let Value::Object(mut obj) = value else {
        return Err(LockfileError::Invalid(format!(
            "nfu.lock: override '{path}' must be an object"
        )));
    };
    let source = match obj.remove("source") {
        Some(Value::String(s)) if !s.is_empty() => s,
        _ => {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: override '{path}' is missing 'source'"
            )));
        }
    };

    match source.as_str() {
        "input" => {
            reject_unknown_keys(path, &obj, ALLOWED_INPUT_FIELDS)?;
            let raw: RawInputOverride = serde_json::from_value(Value::Object(obj))?;
            Ok(OverrideEntry {
                source: OverrideSource::Input { input: raw.input },
                reason: raw.reason,
                detail: raw.detail,
                candidate_nixpkgs_rev: raw.candidate_nixpkgs_rev,
            })
        }
        "release" => {
            reject_unknown_keys(path, &obj, ALLOWED_RELEASE_FIELDS)?;
            validate_strict_locked_keys(&format!("{path}.locked"), obj.get("locked"))?;
            let raw: RawReleaseOverride = serde_json::from_value(Value::Object(obj))?;
            Ok(OverrideEntry {
                source: OverrideSource::Release {
                    locked: raw.locked.0,
                },
                reason: raw.reason,
                detail: raw.detail,
                candidate_nixpkgs_rev: raw.candidate_nixpkgs_rev,
            })
        }
        "last-known-good" => {
            reject_unknown_keys(path, &obj, ALLOWED_LKG_FIELDS)?;
            validate_strict_locked_keys(&format!("{path}.locked"), obj.get("locked"))?;
            let raw: RawLastKnownGoodOverride = serde_json::from_value(Value::Object(obj))?;
            Ok(OverrideEntry {
                source: OverrideSource::LastKnownGood {
                    locked: raw.locked.0,
                    approved_commit: raw.approved_commit,
                },
                reason: raw.reason,
                detail: raw.detail,
                candidate_nixpkgs_rev: raw.candidate_nixpkgs_rev,
            })
        }
        other => Err(LockfileError::Invalid(format!(
            "nfu.lock: override '{path}' has unsupported source '{other}' (expected 'input', 'release' or 'last-known-good')"
        ))),
    }
}

impl FromStr for NfuLock {
    type Err = LockfileError;

    fn from_str(raw: &str) -> Result<Self> {
        let parsed: RawNfuLock = serde_json::from_str(raw)?;
        Self::try_from(parsed)
    }
}

impl NfuLock {
    pub(crate) fn new(
        version: u32,
        overrides: BTreeMap<String, OverrideEntry>,
        targets: BTreeMap<String, BTreeMap<String, OverrideEntry>>,
    ) -> Result<Self> {
        if version != 1 {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: unsupported version {version} (expected 1)"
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

    #[must_use]
    pub(crate) const fn empty() -> Self {
        Self {
            version: 1,
            overrides: BTreeMap::new(),
            targets: BTreeMap::new(),
        }
    }

    pub(crate) const fn global_overrides(&self) -> &BTreeMap<String, OverrideEntry> {
        &self.overrides
    }

    pub(crate) fn references_input(&self, input_name: &str) -> bool {
        self.overrides
            .values()
            .chain(self.targets.values().flat_map(BTreeMap::values))
            .any(|entry| match &entry.source {
                OverrideSource::Input { input } => input == input_name,
                // A module can choose the input for a pin without recording its name.
                OverrideSource::Release { .. } | OverrideSource::LastKnownGood { .. } => true,
            })
    }

    pub(crate) fn effective_overrides(&self, target: &str) -> BTreeMap<String, OverrideEntry> {
        let mut merged = self.overrides.clone();
        if let Some(target_overrides) = self.targets.get(target) {
            for (package, entry) in target_overrides {
                merged.insert(package.clone(), entry.clone());
            }
        }
        merged
    }

    pub(crate) fn set_overrides_for_target(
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

    pub(crate) fn to_pretty_string(&self) -> Result<String> {
        let raw = RawNfuLockRef {
            overrides: &self.overrides,
            targets: self
                .targets
                .iter()
                .map(|(name, overrides)| (name.as_str(), RawTargetOverridesRef { overrides }))
                .collect(),
            version: self.version,
        };
        let mut output = serde_json::to_string_pretty(&raw)?;
        output.push('\n');
        Ok(output)
    }

    pub(crate) fn semantic_overrides_eq(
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
        match &entry.source {
            OverrideSource::Input { input } => {
                if input.trim().is_empty() {
                    return Err(LockfileError::Invalid(format!(
                        "nfu.lock: override '{name}' in '{context}' with source 'input' must specify non-empty 'input'"
                    )));
                }
            }
            OverrideSource::Release { locked } => {
                if locked.rev().is_none() {
                    return Err(LockfileError::Invalid(format!(
                        "nfu.lock: release override '{name}' in '{context}' requires a locked rev"
                    )));
                }
            }
            OverrideSource::LastKnownGood { .. } => {}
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
            "host",
            true,
            BTreeMap::from([
                ("foo.bar".into(), entry.clone()),
                ("foo.baz".into(), entry.clone()),
            ]),
        );
        assert!(lock.validate_paths("host").is_ok());
        lock.set_overrides_for_target(
            "server",
            true,
            BTreeMap::from([("foo".into(), entry.clone())]),
        );
        assert!(lock.validate_paths("server").is_ok());
        lock.overrides.insert("foo".into(), entry);
        assert!(
            lock.validate_paths("host")
                .unwrap_err()
                .to_string()
                .contains("foo.bar")
        );
    }

    #[test]
    fn release_roundtrip_is_target_scoped_and_requires_both_pins() {
        let mut raw = serde_json::json!({
            "version": 1,
            "targets": {"host":{"overrides":{"browser":{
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
            lock.effective_overrides("host")["browser"]
                .source
                .display_label(),
            "release (abc123)"
        );
        assert_eq!(
            lock.to_pretty_string()
                .expect("serialize")
                .parse::<NfuLock>()
                .unwrap(),
            lock
        );
        for field in ["rev", "narHash"] {
            let mut invalid = raw.clone();
            invalid["targets"]["host"]["overrides"]["browser"]["locked"][field] =
                serde_json::Value::Null;
            assert!(invalid.to_string().parse::<NfuLock>().is_err());
        }
        raw["targets"]["host"]["overrides"]["browser"]["source"] = "last-known-good".into();
        assert!(raw.to_string().parse::<NfuLock>().is_ok());
    }

    #[test]
    fn roundtrip_preserves_schema() {
        let mut lock = NfuLock::empty();
        assert_eq!(
            lock.to_pretty_string().expect("serialize"),
            "{\n  \"overrides\": {},\n  \"version\": 1\n}\n"
        );
        let mut overrides = BTreeMap::new();
        overrides.insert("qutebrowser".to_string(), input_override("nixpkgs-stable"));
        lock.set_overrides_for_target("", false, overrides);
        let reparsed = NfuLock::from_str(&lock.to_pretty_string().expect("serialize"))
            .expect("valid nfu.lock");
        assert_eq!(lock, reparsed);
    }

    #[test]
    fn multi_target_set_clears_global_legacy_overrides() {
        let mut global = BTreeMap::new();
        global.insert("legacy".to_string(), input_override("nixpkgs-stable"));
        let mut lock = NfuLock::new(1, global, BTreeMap::new()).expect("valid lock");
        let mut target = BTreeMap::new();
        target.insert("current".to_string(), input_override("nixpkgs-stable"));
        lock.set_overrides_for_target("host", true, target.clone());
        assert!(lock.global_overrides().is_empty());
        assert_eq!(lock.effective_overrides("host"), target);
        assert_eq!(
            NfuLock::from_str(&lock.to_pretty_string().expect("serialize"))
                .expect("valid multi-target nfu.lock"),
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
    fn semantic_eq_ignores_detail_when_source_and_reason_match() {
        let mut a = input_override("nixpkgs-stable");
        a.detail = "first diagnostic".to_string();
        let mut b = input_override("nixpkgs-stable");
        b.detail = "second diagnostic".to_string();
        assert!(a.semantic_eq(&b));

        b.reason = OverrideReason::BuildFailure;
        assert!(!a.semantic_eq(&b));
    }

    #[test]
    fn empty_input_override_is_rejected() {
        for raw in [
            r#"{"version":1,"overrides":{"hello":{"source":"input","input":""}}}"#,
            r#"{"version":1,"overrides":{"hello":{"source":"input","input":"   "}}}"#,
            r#"{"version":1,"overrides":{},"targets":{"host":{"overrides":{"hello":{"source":"input","input":""}}}}}"#,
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
            let via_serde: NfuLock =
                serde_json::from_str(&raw).expect("serde try_from deserialization");
            assert_eq!(parsed, via_serde);
            let reparsed = NfuLock::from_str(&parsed.to_pretty_string().expect("serialize"))
                .expect("valid fixture roundtrip");
            assert_eq!(
                parsed,
                reparsed,
                "roundtrip mismatch for {}",
                path.display()
            );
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
            assert!(
                serde_json::from_str::<NfuLock>(&raw).is_err(),
                "invalid fixture '{}' unexpectedly deserialized",
                path.display()
            );
        }
    }

    #[test]
    fn rejects_unknown_fields_with_field_paths_across_all_levels() {
        let cases = [
            (r#"{"version":1,"extra":true}"#, "unexpected field 'extra'"),
            (r#"{"version":1,"extra":null}"#, "unexpected field 'extra'"),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{}},"inactive":{"overrides":{},"extra":"nope"}}}"#,
                "unexpected field 'targets.inactive.extra'",
            ),
            (
                r#"{"version":1,"overrides":{"hello":{"source":"input","input":"nixpkgs-stable","extra":1}}}"#,
                "unexpected field 'overrides.hello.extra'",
            ),
            (
                r#"{"version":1,"overrides":{"hello":{"source":"input","input":"nixpkgs-stable","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"}}}}"#,
                "unexpected field 'overrides.hello.locked'",
            ),
            (
                r#"{"version":1,"overrides":{"hello":{"source":"input","input":"nixpkgs-stable","approvedCommit":null}}}"#,
                "unexpected field 'overrides.hello.approvedCommit'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"input":"nixpkgs-stable"}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.input'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"approvedCommit":"deadbeef"}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.approvedCommit'",
            ),
            (
                r#"{"version":1,"overrides":{"hello":{"source":"last-known-good","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"input":"nixpkgs-stable"}}}"#,
                "unexpected field 'overrides.hello.input'",
            ),
            (
                r#"{"version":1,"overrides":{"hello":{"source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a","lastModified":1700000000}}}}"#,
                "unexpected field 'overrides.hello.locked.lastModified'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{}},"inactive":{"overrides":{"hello":{"source":"last-known-good","locked":{"type":"path","path":"/tmp/nixpkgs","narHash":"sha256-a","extra":null}}}}}}"#,
                "unexpected field 'targets.inactive.overrides.hello.locked.extra'",
            ),
        ];
        for (raw, expected) in cases {
            let err = NfuLock::from_str(raw).expect_err(&format!("expected failure for {raw}"));
            assert!(
                err.to_string().contains(expected),
                "expected '{expected}' in '{err}' for {raw}"
            );
            assert!(serde_json::from_str::<NfuLock>(raw).is_err());
        }
    }

    #[test]
    fn direct_override_entry_deserialization_rejects_unknown_fields() {
        let valid = r#"{"source":"input","input":"nixpkgs-stable"}"#;
        let parsed: OverrideEntry = serde_json::from_str(valid).expect("valid override entry");
        assert!(matches!(
            parsed.source,
            OverrideSource::Input { ref input } if input == "nixpkgs-stable"
        ));

        let invalid = r#"{"source":"input","input":"nixpkgs-stable","extra":123}"#;
        let err = serde_json::from_str::<OverrideEntry>(invalid)
            .expect_err("direct OverrideEntry must reject unknown fields");
        assert!(err.to_string().contains("unexpected field"), "{err}");

        let invalid_locked = r#"{"source":"release","locked":{"type":"path","path":"/a","rev":"1","narHash":"sha256-a","lastModified":1}}"#;
        let err = serde_json::from_str::<OverrideEntry>(invalid_locked)
            .expect_err("direct OverrideEntry must reject unknown locked fields");
        assert!(err.to_string().contains("unexpected field"), "{err}");
    }

    #[test]
    fn flake_lock_still_accepts_nix_locked_metadata() {
        let locked_val = serde_json::json!({
            "type": "github",
            "owner": "NixOS",
            "repo": "nixpkgs",
            "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "narHash": "sha256-test=",
            "lastModified": 1_700_000_000
        });
        let locked = LockedSource::from_json(&locked_val).expect("flake.lock allows lastModified");
        assert_eq!(
            locked.rev(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn input_with_surrounding_unicode_whitespace_preserves_original_value() {
        let raw = "{\"version\":1,\"overrides\":{\"hello\":{\"source\":\"input\",\"input\":\"\\u2003nixpkgs-stable\\u00a0\"}}}";
        let lock = NfuLock::from_str(raw).expect("visible characters with surrounding whitespace");
        assert!(matches!(
            &lock.global_overrides()["hello"].source,
            OverrideSource::Input { input } if input == "\u{2003}nixpkgs-stable\u{00a0}"
        ));
    }

    #[test]
    fn unicode_whitespace_set_matches_rust_trim_definition() {
        let expected_ws: [char; 25] = [
            '\u{0009}', '\u{000A}', '\u{000B}', '\u{000C}', '\u{000D}', '\u{0020}', '\u{0085}',
            '\u{00A0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
            '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}',
            '\u{2029}', '\u{202F}', '\u{205F}', '\u{3000}',
        ];
        for ch in expected_ws {
            assert!(ch.is_whitespace(), "U+{:04X} must be whitespace", ch as u32);
            let mut s = String::new();
            s.push(ch);
            assert!(s.trim().is_empty());
        }
        for non_ws in ['\u{200B}', '\u{FEFF}', '\u{2014}', 'a'] {
            assert!(!non_ws.is_whitespace());
        }
        #[cfg(not(miri))]
        {
            let all_ws: Vec<char> = ('\0'..=char::MAX).filter(|c| c.is_whitespace()).collect();
            assert_eq!(all_ws.as_slice(), expected_ws.as_slice());
        }
    }
}
