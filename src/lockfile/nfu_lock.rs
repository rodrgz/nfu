use std::borrow::Cow;
use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use super::flake_lock::{ALLOWED_LOCKED_FIELDS, LockedSource};
use super::{LockfileError, Result};

const ALLOWED_ROOT_FIELDS: &[&str] = &["version", "targets"];
const ALLOWED_TARGET_FIELDS: &[&str] = &["overrides"];
const ALLOWED_INPUT_FIELDS: &[&str] = &["input", "reason", "detail"];
const ALLOWED_PINNED_FIELDS: &[&str] = &["locked", "reason", "detail"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum OverrideReason {
    CacheMiss,
    EvalFailure,
}

impl OverrideReason {
    pub(crate) const fn display_label(self) -> &'static str {
        match self {
            Self::CacheMiss => "Cache miss",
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
    LastKnownGood { locked: LockedSource },
}

impl OverrideSource {
    pub(crate) fn display_label(&self) -> Cow<'_, str> {
        match self {
            Self::Input { input } => Cow::Borrowed(input.as_str()),
            Self::Release { locked } => Cow::Owned(format!("release ({})", locked.short_rev())),
            Self::LastKnownGood { locked } => {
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
#[serde(try_from = "RawOverrideValue")]
pub(crate) struct OverrideEntry {
    #[serde(flatten)]
    pub(crate) source: OverrideSource,
    pub(crate) reason: OverrideReason,
    /// What nfu found, in its own words. Never what Nix printed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) detail: String,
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
#[serde(deny_unknown_fields)]
struct RawInputOverride {
    input: String,
    reason: OverrideReason,
    #[serde(default)]
    detail: String,
}

/// A release or last-known-good override, which pins its source.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPinnedOverride {
    locked: StrictLockedSource,
    reason: OverrideReason,
    #[serde(default)]
    detail: String,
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

    let targets = match raw.remove("targets") {
        Some(value) => parse_targets_map(value)?,
        None => BTreeMap::new(),
    };

    NfuLock::new(version, targets)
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

    let pinned = |mut obj: Map<String, Value>| -> Result<RawPinnedOverride> {
        reject_unknown_keys(path, &obj, ALLOWED_PINNED_FIELDS)?;
        validate_strict_locked_keys(&format!("{path}.locked"), obj.get("locked"))?;
        Ok(serde_json::from_value(Value::Object(std::mem::take(
            &mut obj,
        )))?)
    };
    let (source, reason, detail) = match source.as_str() {
        "input" => {
            reject_unknown_keys(path, &obj, ALLOWED_INPUT_FIELDS)?;
            let raw: RawInputOverride = serde_json::from_value(Value::Object(obj))?;
            (
                OverrideSource::Input { input: raw.input },
                raw.reason,
                raw.detail,
            )
        }
        "release" => {
            let raw = pinned(obj)?;
            let locked = raw.locked.0;
            (OverrideSource::Release { locked }, raw.reason, raw.detail)
        }
        "last-known-good" => {
            let raw = pinned(obj)?;
            let locked = raw.locked.0;
            (
                OverrideSource::LastKnownGood { locked },
                raw.reason,
                raw.detail,
            )
        }
        other => {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: override '{path}' has unsupported source '{other}' (expected 'input', 'release' or 'last-known-good')"
            )));
        }
    };
    Ok(OverrideEntry {
        source,
        reason,
        detail,
    })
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
        targets: BTreeMap<String, BTreeMap<String, OverrideEntry>>,
    ) -> Result<Self> {
        if version != 1 {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: unsupported version {version} (expected 1)"
            )));
        }
        for (target, entries) in &targets {
            validate_override_entries(&format!("targets.{target}.overrides"), entries)?;
        }
        Ok(Self { version, targets })
    }

    /// A leaf and its parent cannot both be replaced by a single overlay.
    pub(crate) fn validate_paths(&self, target: &str) -> Result<()> {
        let Some(entries) = self.targets.get(target) else {
            return Ok(());
        };
        for path in entries.keys() {
            if path.split('.').any(str::is_empty) {
                return Err(LockfileError::Invalid(format!(
                    "empty component in override '{path}'"
                )));
            }
            for (index, _) in path.match_indices('.') {
                let parent = &path[..index];
                if entries.contains_key(parent) {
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
            targets: BTreeMap::new(),
        }
    }

    pub(crate) fn references_input(&self, input_name: &str) -> bool {
        self.targets
            .values()
            .flat_map(BTreeMap::values)
            .any(|entry| match &entry.source {
                OverrideSource::Input { input } => input == input_name,
                // A module can choose the input for a pin without recording its name.
                OverrideSource::Release { .. } | OverrideSource::LastKnownGood { .. } => true,
            })
    }

    pub(crate) fn target_names(&self) -> impl Iterator<Item = &str> {
        self.targets.keys().map(String::as_str)
    }

    pub(crate) fn effective_overrides(&self, target: &str) -> BTreeMap<String, OverrideEntry> {
        self.targets.get(target).cloned().unwrap_or_default()
    }

    pub(crate) fn set_overrides_for_target(
        &mut self,
        target: &str,
        new_overrides: BTreeMap<String, OverrideEntry>,
    ) {
        if new_overrides.is_empty() {
            self.targets.remove(target);
        } else {
            self.targets.insert(target.to_string(), new_overrides);
        }
    }

    pub(crate) fn to_pretty_string(&self) -> Result<String> {
        let raw = RawNfuLockRef {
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
        }
    }

    #[test]
    fn nested_paths_conflict_only_with_ancestors_in_the_same_effective_set() {
        let entry = input_override("nixpkgs-stable");
        let mut lock = NfuLock::empty();
        lock.set_overrides_for_target(
            "host",
            BTreeMap::from([
                ("foo.bar".into(), entry.clone()),
                ("foo.baz".into(), entry.clone()),
            ]),
        );
        lock.set_overrides_for_target("server", BTreeMap::from([("foo".into(), entry.clone())]));
        assert!(lock.validate_paths("host").is_ok());
        assert!(lock.validate_paths("server").is_ok());
        lock.set_overrides_for_target(
            "host",
            BTreeMap::from([("foo".into(), entry.clone()), ("foo.bar".into(), entry)]),
        );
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
                "reason": "cache-miss",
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
            "{\n  \"targets\": {},\n  \"version\": 1\n}\n"
        );
        let mut overrides = BTreeMap::new();
        overrides.insert("qutebrowser".to_string(), input_override("nixpkgs-stable"));
        lock.set_overrides_for_target("host", overrides);
        let reparsed = NfuLock::from_str(&lock.to_pretty_string().expect("serialize"))
            .expect("valid nfu.lock");
        assert_eq!(lock, reparsed);
    }

    #[test]
    fn a_target_without_overrides_is_left_out() {
        let mut lock = NfuLock::empty();
        let overrides = BTreeMap::from([("hello".into(), input_override("nixpkgs-stable"))]);
        lock.set_overrides_for_target("host", overrides);
        lock.set_overrides_for_target("host", BTreeMap::new());
        assert_eq!(lock, NfuLock::empty());
    }

    #[test]
    fn invalid_version_is_rejected_by_constructor() {
        let error = NfuLock::new(2, BTreeMap::new()).expect_err("unsupported version");
        assert!(error.to_string().contains("unsupported version 2"));
    }

    #[test]
    fn semantic_eq_ignores_detail_when_source_and_reason_match() {
        let mut a = input_override("nixpkgs-stable");
        a.detail = "first diagnostic".to_string();
        let mut b = input_override("nixpkgs-stable");
        b.detail = "second diagnostic".to_string();
        assert!(a.semantic_eq(&b));

        b.reason = OverrideReason::EvalFailure;
        assert!(!a.semantic_eq(&b));
    }

    #[test]
    fn empty_input_override_is_rejected() {
        for raw in [
            r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"source":"input","input":"","reason":"cache-miss"}}}}}"#,
            r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"source":"input","input":"   ","reason":"cache-miss"}}}}}"#,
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
                r#"{"version":1,"overrides":{}}"#,
                "unexpected field 'overrides'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{}},"inactive":{"overrides":{},"extra":"nope"}}}"#,
                "unexpected field 'targets.inactive.extra'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"reason":"cache-miss","source":"input","input":"s","extra":1}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.extra'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"reason":"cache-miss","source":"input","input":"s","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"}}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.locked'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"reason":"cache-miss","source":"input","input":"s","candidateNixpkgsRev":"abc"}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.candidateNixpkgsRev'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"reason":"cache-miss","source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"input":"s"}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.input'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"reason":"cache-miss","source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"approvedCommit":"deadbeef"}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.approvedCommit'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"reason":"cache-miss","source":"last-known-good","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"approvedCommit":"deadbeef"}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.approvedCommit'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"reason":"cache-miss","source":"last-known-good","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"input":"s"}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.input'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{"hello":{"reason":"cache-miss","source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a","lastModified":1700000000}}}}}}"#,
                "unexpected field 'targets.host.overrides.hello.locked.lastModified'",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{}},"inactive":{"overrides":{"hello":{"reason":"cache-miss","source":"last-known-good","locked":{"type":"path","path":"/tmp/nixpkgs","narHash":"sha256-a","extra":null}}}}}}"#,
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
        let valid = r#"{"source":"input","input":"nixpkgs-stable","reason":"cache-miss"}"#;
        let parsed: OverrideEntry = serde_json::from_str(valid).expect("valid override entry");
        assert!(matches!(
            parsed.source,
            OverrideSource::Input { ref input } if input == "nixpkgs-stable"
        ));

        let invalid =
            r#"{"source":"input","input":"nixpkgs-stable","reason":"cache-miss","extra":123}"#;
        let err = serde_json::from_str::<OverrideEntry>(invalid)
            .expect_err("direct OverrideEntry must reject unknown fields");
        assert!(err.to_string().contains("unexpected field"), "{err}");

        let invalid_locked = r#"{"source":"release","reason":"cache-miss","locked":{"type":"path","path":"/a","rev":"1","narHash":"sha256-a","lastModified":1}}"#;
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
        let raw = "{\"version\":1,\"targets\":{\"host\":{\"overrides\":{\"hello\":{\"source\":\"input\",\"reason\":\"cache-miss\",\"input\":\"\\u2003nixpkgs-stable\\u00a0\"}}}}}";
        let lock = NfuLock::from_str(raw).expect("visible characters with surrounding whitespace");
        assert!(matches!(
            &lock.effective_overrides("host")["hello"].source,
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
