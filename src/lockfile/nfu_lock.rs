use std::borrow::Cow;
use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use super::flake_lock::{ALLOWED_LOCKED_FIELDS, LockedSource};
use super::{LockfileError, Result};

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
#[serde(tag = "source", rename_all = "kebab-case")]
pub(crate) enum OverrideSource {
    Input { input: String },
    Release { locked: LockedSource },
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
#[serde(from = "RawOverride")]
pub(crate) struct OverrideEntry {
    #[serde(flatten)]
    pub(crate) source: OverrideSource,
    pub(crate) reason: OverrideReason,
    /// What nfu found, in its own words. Never what Nix printed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) detail: String,
}

/// `OverrideEntry` as it is in the file. Serde cannot reject unknown fields of
/// a flattened enum, so every variant repeats `reason` and `detail`.
#[derive(Deserialize)]
#[serde(
    tag = "source",
    rename_all = "kebab-case",
    deny_unknown_fields,
    expecting = "an object"
)]
enum RawOverride {
    Input {
        input: String,
        reason: OverrideReason,
        #[serde(default)]
        detail: String,
    },
    Release {
        #[serde(deserialize_with = "strict_locked")]
        locked: LockedSource,
        reason: OverrideReason,
        #[serde(default)]
        detail: String,
    },
    LastKnownGood {
        #[serde(deserialize_with = "strict_locked")]
        locked: LockedSource,
        reason: OverrideReason,
        #[serde(default)]
        detail: String,
    },
}

impl From<RawOverride> for OverrideEntry {
    fn from(raw: RawOverride) -> Self {
        let (source, reason, detail) = match raw {
            RawOverride::Input {
                input,
                reason,
                detail,
            } => (OverrideSource::Input { input }, reason, detail),
            RawOverride::Release {
                locked,
                reason,
                detail,
            } => (OverrideSource::Release { locked }, reason, detail),
            RawOverride::LastKnownGood {
                locked,
                reason,
                detail,
            } => (OverrideSource::LastKnownGood { locked }, reason, detail),
        };
        Self {
            source,
            reason,
            detail,
        }
    }
}

/// A locked source without the metadata that only `flake.lock` may hold.
fn strict_locked<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<LockedSource, D::Error> {
    use serde::de::Error as _;

    let raw = Value::deserialize(deserializer)?;
    let mut fields = raw.as_object().into_iter().flat_map(|fields| fields.keys());
    if let Some(key) = fields.find(|key| !ALLOWED_LOCKED_FIELDS.contains(&key.as_str())) {
        return Err(D::Error::custom(format!("unknown field `locked.{key}`")));
    }
    LockedSource::from_json(&raw).map_err(D::Error::custom)
}

impl OverrideEntry {
    pub(crate) fn semantic_eq(&self, other: &Self) -> bool {
        self.source == other.source && self.reason == other.reason
    }
}

/// The overrides of one target, and what they were chosen against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, expecting = "an object")]
pub(crate) struct TargetLock {
    #[serde(default)]
    overrides: BTreeMap<String, OverrideEntry>,
    /// The primary input of the target's policy when the overrides were chosen.
    /// Required with overrides, so that `rollback` needs no configuration.
    #[serde(
        default,
        deserialize_with = "present_string",
        skip_serializing_if = "Option::is_none"
    )]
    primary: Option<String>,
}

impl TargetLock {
    pub(crate) fn new(primary: &str, overrides: BTreeMap<String, OverrideEntry>) -> Self {
        Self {
            overrides,
            primary: Some(primary.to_owned()),
        }
    }
}

/// An optional field that may be left out but not be `null`.
fn present_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Value")]
pub(crate) struct NfuLock {
    version: u32,
    targets: BTreeMap<String, TargetLock>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, expecting = "an object")]
struct RawNfuLock {
    version: u32,
    #[serde(default)]
    targets: BTreeMap<String, TargetLock>,
}

#[derive(Serialize)]
struct RawNfuLockRef<'a> {
    targets: &'a BTreeMap<String, TargetLock>,
    version: u32,
}

/// By way of `Value`, which keeps the last of repeated keys, as Nix does.
impl TryFrom<Value> for NfuLock {
    type Error = LockfileError;

    fn try_from(json: Value) -> Result<Self> {
        if has_array_for_object(&json) {
            return Err(LockfileError::Invalid(
                "nfu.lock: unexpected array".to_owned(),
            ));
        }
        let raw: RawNfuLock = serde_path_to_error::deserialize(json)
            .map_err(|error| LockfileError::Invalid(format!("nfu.lock: {error}")))?;
        Self::new(raw.version, raw.targets)
    }
}

/// Whether an array stands where the root, a target or an override belongs.
/// Serde would read it as that object, field by field.
fn has_array_for_object(root: &Value) -> bool {
    fn members<'a>(object: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
        let members = object.get(key).and_then(Value::as_object);
        members.into_iter().flat_map(Map::values)
    }
    root.is_array()
        || members(root, "targets")
            .any(|target| target.is_array() || members(target, "overrides").any(Value::is_array))
}

impl FromStr for NfuLock {
    type Err = LockfileError;

    fn from_str(raw: &str) -> Result<Self> {
        Self::try_from(serde_json::from_str::<Value>(raw)?)
    }
}

impl NfuLock {
    pub(crate) fn new(version: u32, targets: BTreeMap<String, TargetLock>) -> Result<Self> {
        if version != 1 {
            return Err(LockfileError::Invalid(format!(
                "nfu.lock: unsupported version {version} (expected 1)"
            )));
        }
        for (target, lock) in &targets {
            validate_primary(target, lock)?;
            validate_override_entries(&format!("targets.{target}.overrides"), &lock.overrides)?;
        }
        Ok(Self { version, targets })
    }

    /// A leaf and its parent cannot both be replaced by a single overlay.
    pub(crate) fn validate_paths(&self, target: &str) -> Result<()> {
        let Some(TargetLock {
            overrides: entries, ..
        }) = self.targets.get(target)
        else {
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

    /// Whether a target records the input as its primary or overrides a package
    /// with it. Release and last-known-good pins are relative to the primary.
    pub(crate) fn references_input(&self, input_name: &str) -> bool {
        self.targets.values().any(|target| {
            target.primary.as_deref() == Some(input_name)
                || target.overrides.values().any(|entry| {
                    matches!(&entry.source, OverrideSource::Input { input } if input == input_name)
                })
        })
    }

    pub(crate) fn target_names(&self) -> impl Iterator<Item = &str> {
        self.targets.keys().map(String::as_str)
    }

    pub(crate) fn effective_overrides(&self, target: &str) -> BTreeMap<String, OverrideEntry> {
        self.targets
            .get(target)
            .map(|lock| lock.overrides.clone())
            .unwrap_or_default()
    }

    pub(crate) fn primary_for_target(&self, target: &str) -> Option<&str> {
        self.targets.get(target)?.primary.as_deref()
    }

    /// A target without overrides is left out, with its primary.
    pub(crate) fn set_overrides_for_target(
        &mut self,
        target: &str,
        primary: &str,
        new_overrides: BTreeMap<String, OverrideEntry>,
    ) {
        if new_overrides.is_empty() {
            self.remove_target(target);
        } else {
            self.targets
                .insert(target.to_string(), TargetLock::new(primary, new_overrides));
        }
    }

    pub(crate) fn remove_target(&mut self, target: &str) {
        self.targets.remove(target);
    }

    pub(crate) fn to_pretty_string(&self) -> Result<String> {
        let raw = RawNfuLockRef {
            targets: &self.targets,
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

fn validate_primary(target: &str, lock: &TargetLock) -> Result<()> {
    match lock.primary.as_deref() {
        Some("") => Err(LockfileError::Invalid(format!(
            "nfu.lock: 'targets.{target}.primary' must be a non-empty string"
        ))),
        None if !lock.overrides.is_empty() => Err(LockfileError::Invalid(format!(
            "nfu.lock: 'targets.{target}' has overrides but no 'primary' input"
        ))),
        _ => Ok(()),
    }
}

fn validate_override_entries(
    context: &str,
    entries: &BTreeMap<String, OverrideEntry>,
) -> Result<()> {
    for (name, entry) in entries {
        match &entry.source {
            OverrideSource::Input { input } => {
                if input.is_empty() {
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
            "nixpkgs",
            BTreeMap::from([
                ("foo.bar".into(), entry.clone()),
                ("foo.baz".into(), entry.clone()),
            ]),
        );
        lock.set_overrides_for_target(
            "server",
            "nixpkgs",
            BTreeMap::from([("foo".into(), entry.clone())]),
        );
        assert!(lock.validate_paths("host").is_ok());
        assert!(lock.validate_paths("server").is_ok());
        lock.set_overrides_for_target(
            "host",
            "nixpkgs",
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
            "targets": {"host":{"primary": "nixpkgs", "overrides":{"browser":{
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
        lock.set_overrides_for_target("host", "nixpkgs", overrides);
        let serialized = lock.to_pretty_string().expect("serialize");
        assert!(
            serialized.contains("\"primary\": \"nixpkgs\""),
            "{serialized}"
        );
        let reparsed = NfuLock::from_str(&lock.to_pretty_string().expect("serialize"))
            .expect("valid nfu.lock");
        assert_eq!(lock, reparsed);
    }

    #[test]
    fn a_target_without_overrides_is_left_out() {
        let mut lock = NfuLock::empty();
        let overrides = BTreeMap::from([("hello".into(), input_override("nixpkgs-stable"))]);
        lock.set_overrides_for_target("host", "nixpkgs", overrides);
        lock.set_overrides_for_target("host", "nixpkgs", BTreeMap::new());
        assert_eq!(lock, NfuLock::empty());
    }

    #[test]
    fn invalid_version_is_rejected_by_constructor() {
        let error = NfuLock::new(2, BTreeMap::new()).expect_err("unsupported version");
        assert!(error.to_string().contains("unsupported version 2"));
    }

    #[test]
    fn overrides_need_a_non_empty_primary() {
        let entry = r#"{"source":"input","input":"nixpkgs-stable","reason":"cache-miss"}"#;
        let cases = [
            (String::new(), "has overrides but no 'primary' input"),
            (r#","primary":"""#.to_owned(), "must be a non-empty string"),
            (
                r#","primary":null"#.to_owned(),
                "targets.host.primary: invalid type: null",
            ),
            (
                r#","primary":1"#.to_owned(),
                "targets.host.primary: invalid type: integer",
            ),
        ];
        for (primary, expected) in cases {
            let raw = format!(
                r#"{{"version":1,"targets":{{"host":{{"overrides":{{"hello":{entry}}}{primary}}}}}}}"#
            );
            let err = NfuLock::from_str(&raw).expect_err(&format!("expected failure for {raw}"));
            assert!(err.to_string().contains(expected), "{err} for {raw}");
        }
    }

    #[test]
    fn an_input_is_referenced_as_primary_or_as_an_override_source() {
        let raw = r#"{"version":1,"targets":{"host":{"primary":"unstable","overrides":{"hello":{"source":"last-known-good","reason":"cache-miss","locked":{"type":"path","path":"/a","narHash":"sha256-a"}}}},"server":{"primary":"nixpkgs","overrides":{"hello":{"source":"input","input":"stable","reason":"cache-miss"}}},"idle":{"primary":"recorded"}}}"#;
        let lock: NfuLock = raw.parse().expect("valid lock");
        for input in ["unstable", "nixpkgs", "stable", "recorded"] {
            assert!(lock.references_input(input), "{input}");
        }
        assert!(!lock.references_input("home-manager"));
        assert!(!NfuLock::empty().references_input("nixpkgs"));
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
        let raw = r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"source":"input","input":"","reason":"cache-miss"}}}}}"#;
        let err = NfuLock::from_str(raw).expect_err("empty input must fail");
        assert!(err.to_string().contains("non-empty 'input'"), "{err}");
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
            (
                r#"{"version":1,"extra":true}"#,
                "extra: unknown field `extra`",
            ),
            (
                r#"{"version":1,"extra":null}"#,
                "extra: unknown field `extra`",
            ),
            (
                r#"{"version":1,"overrides":{}}"#,
                "overrides: unknown field `overrides`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{}},"inactive":{"overrides":{},"extra":"nope"}}}"#,
                "targets.inactive.extra: unknown field `extra`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"input","input":"s","extra":1}}}}}"#,
                "targets.host.overrides.hello: unknown field `extra`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"input","input":"s","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"}}}}}}"#,
                "targets.host.overrides.hello: unknown field `locked`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"input","input":"s","candidateNixpkgsRev":"abc"}}}}}"#,
                "targets.host.overrides.hello: unknown field `candidateNixpkgsRev`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"input":"s"}}}}}"#,
                "targets.host.overrides.hello: unknown field `input`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"approvedCommit":"deadbeef"}}}}}"#,
                "targets.host.overrides.hello: unknown field `approvedCommit`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"last-known-good","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"approvedCommit":"deadbeef"}}}}}"#,
                "targets.host.overrides.hello: unknown field `approvedCommit`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"last-known-good","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a"},"input":"s"}}}}}"#,
                "targets.host.overrides.hello: unknown field `input`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"release","locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"abc","narHash":"sha256-a","lastModified":1700000000}}}}}}"#,
                "targets.host.overrides.hello: unknown field `locked.lastModified`",
            ),
            (
                r#"{"version":1,"targets":{"host":{"overrides":{}},"inactive":{"primary":"nixpkgs","overrides":{"hello":{"reason":"cache-miss","source":"last-known-good","locked":{"type":"path","path":"/tmp/nixpkgs","narHash":"sha256-a","extra":null}}}}}}"#,
                "targets.inactive.overrides.hello: unknown field `locked.extra`",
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
        assert!(err.to_string().contains("unknown field"), "{err}");

        let invalid_locked = r#"{"source":"release","reason":"cache-miss","locked":{"type":"path","path":"/a","rev":"1","narHash":"sha256-a","lastModified":1}}"#;
        let err = serde_json::from_str::<OverrideEntry>(invalid_locked)
            .expect_err("direct OverrideEntry must reject unknown locked fields");
        assert!(err.to_string().contains("unknown field"), "{err}");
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
}
