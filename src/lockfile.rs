use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::error::{NfuError, Result};

const ALLOWED_LOCKED_FIELDS: &[&str] = &[
    "type", "owner", "repo", "rev", "narHash", "url", "host", "dir", "ref",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedSource {
    pub fields: BTreeMap<String, String>,
}

impl Serialize for LockedSource {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.fields.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for LockedSource {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = BTreeMap::<String, Value>::deserialize(deserializer)?;
        let mut fields = BTreeMap::new();
        for &key in ALLOWED_LOCKED_FIELDS {
            if let Some(s) = raw.get(key).and_then(Value::as_str) {
                if !s.is_empty() {
                    fields.insert(key.to_string(), s.to_string());
                }
            }
        }
        if !fields.contains_key("type") || !fields.contains_key("narHash") {
            return Err(serde::de::Error::custom(
                "locked source must contain non-empty 'type' and 'narHash'",
            ));
        }
        Ok(Self { fields })
    }
}

impl LockedSource {
    pub fn from_json(val: &Value) -> Result<Self> {
        serde_json::from_value(val.clone())
            .map_err(|e| NfuError::Lockfile(format!("invalid locked source: {}", e)))
    }

    pub fn rev(&self) -> Option<&str> {
        self.fields.get("rev").map(|s| s.as_str())
    }

    pub fn short_rev(&self) -> &str {
        match self.rev() {
            Some(r) if r.len() >= 12 => &r[..12],
            Some(r) => r,
            None => self
                .fields
                .get("narHash")
                .map(|s| s.as_str())
                .unwrap_or("unknown"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FlakeLock {
    raw: Value,
}

impl FromStr for FlakeLock {
    type Err = NfuError;

    fn from_str(content: &str) -> Result<Self> {
        let raw: Value = serde_json::from_str(content)?;
        if raw.get("nodes").and_then(Value::as_object).is_none() {
            return Err(NfuError::Lockfile(
                "flake.lock: missing 'nodes' object".to_string(),
            ));
        }
        Ok(Self { raw })
    }
}

impl FlakeLock {
    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path).map_err(|e| NfuError::io("read", path, e))?;
        content.parse()
    }

    pub fn to_pretty_string(&self) -> String {
        let mut out =
            serde_json::to_string_pretty(&self.raw).expect("FlakeLock JSON serialization");
        out.push('\n');
        out
    }

    pub fn root_input_names(&self) -> Vec<String> {
        let Some(nodes) = self.raw.get("nodes").and_then(Value::as_object) else {
            return Vec::new();
        };
        let Some(root) = nodes.get("root").and_then(Value::as_object) else {
            return Vec::new();
        };
        let Some(inputs) = root.get("inputs").and_then(Value::as_object) else {
            return Vec::new();
        };
        inputs.keys().cloned().collect()
    }

    /// Resolves the actual node name for a root input (handling aliased node names
    /// like `nixpkgs` -> `nixpkgs_3` and follows paths).
    pub fn resolve_root_input_node(&self, input_name: &str) -> Result<String> {
        let nodes = self
            .raw
            .get("nodes")
            .and_then(Value::as_object)
            .ok_or_else(|| NfuError::Lockfile("flake.lock: missing 'nodes'".to_string()))?;
        let root_inputs = nodes
            .get("root")
            .and_then(|v| v.get("inputs"))
            .and_then(Value::as_object)
            .ok_or_else(|| {
                NfuError::Lockfile("flake.lock: missing 'nodes.root.inputs'".to_string())
            })?;
        let ref_val = root_inputs.get(input_name).ok_or_else(|| {
            NfuError::Lockfile(format!("input '{}' not found in flake.lock", input_name))
        })?;
        resolve_input_ref(nodes, ref_val)
    }

    pub fn root_input_locked(&self, input_name: &str) -> Result<LockedSource> {
        let node_name = self.resolve_root_input_node(input_name)?;
        let locked = self
            .raw
            .get("nodes")
            .and_then(|v| v.get(&node_name))
            .and_then(|v| v.get("locked"))
            .ok_or_else(|| {
                NfuError::Lockfile(format!(
                    "flake.lock: node '{}' for input '{}' has no 'locked' section",
                    node_name, input_name
                ))
            })?;
        LockedSource::from_json(locked)
    }

    pub fn root_input_rev(&self, input_name: &str) -> Option<String> {
        self.root_input_locked(input_name)
            .ok()
            .and_then(|l| l.rev().map(|s| s.to_string()))
    }

    /// Restores a single root input and all transitive nodes reachable from it in `baseline`.
    pub fn restore_input_from(
        &self,
        baseline: &FlakeLock,
        input_name: &str,
    ) -> Result<FlakeLock> {
        let base_nodes = baseline
            .raw
            .get("nodes")
            .and_then(Value::as_object)
            .ok_or_else(|| NfuError::Lockfile("baseline flake.lock missing 'nodes'".to_string()))?;
        let base_root_inputs = base_nodes
            .get("root")
            .and_then(|v| v.get("inputs"))
            .and_then(Value::as_object)
            .ok_or_else(|| {
                NfuError::Lockfile("baseline flake.lock missing 'nodes.root.inputs'".to_string())
            })?;
        let base_ref = base_root_inputs
            .get(input_name)
            .ok_or_else(|| {
                NfuError::Lockfile(format!(
                    "input '{}' not found in baseline flake.lock",
                    input_name
                ))
            })?
            .clone();
        let start_node = resolve_input_ref(base_nodes, &base_ref)?;

        // BFS over all direct string-referenced child nodes in baseline.
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(start_node);

        while let Some(node_name) = queue.pop_front() {
            if !seen.insert(node_name.clone()) {
                continue;
            }
            let node = base_nodes.get(&node_name).ok_or_else(|| {
                NfuError::Lockfile(format!("missing node '{}' in baseline flake.lock", node_name))
            })?;
            if let Some(child_inputs) = node.get("inputs").and_then(Value::as_object) {
                for child_ref in child_inputs.values() {
                    if let Some(child_name) = child_ref.as_str() {
                        if !seen.contains(child_name) {
                            queue.push_back(child_name.to_string());
                        }
                    }
                }
            }
        }

        let mut updated = self.raw.clone();
        let cur_nodes = updated
            .as_object_mut()
            .and_then(|o| o.get_mut("nodes"))
            .and_then(Value::as_object_mut)
            .ok_or_else(|| NfuError::Lockfile("flake.lock missing 'nodes'".to_string()))?;

        for node_name in &seen {
            if let Some(base_node) = base_nodes.get(node_name) {
                cur_nodes.insert(node_name.clone(), base_node.clone());
            }
        }

        let cur_root_inputs = cur_nodes
            .get_mut("root")
            .and_then(Value::as_object_mut)
            .and_then(|o| o.get_mut("inputs"))
            .and_then(Value::as_object_mut)
            .ok_or_else(|| {
                NfuError::Lockfile("flake.lock missing 'nodes.root.inputs'".to_string())
            })?;
        cur_root_inputs.insert(input_name.to_string(), base_ref);

        Ok(FlakeLock { raw: updated })
    }
}

fn resolve_input_ref(nodes: &Map<String, Value>, ref_val: &Value) -> Result<String> {
    if let Some(s) = ref_val.as_str() {
        return Ok(s.to_string());
    }
    if let Some(path) = ref_val.as_array() {
        let mut cur_node = "root".to_string();
        for step in path {
            let key = step.as_str().ok_or_else(|| {
                NfuError::Lockfile("flake.lock: non-string follows path step".to_string())
            })?;
            let next_ref = nodes
                .get(&cur_node)
                .and_then(|n| n.get("inputs"))
                .and_then(|i| i.get(key))
                .ok_or_else(|| {
                    NfuError::Lockfile(format!(
                        "flake.lock: broken follows reference '{}' from node '{}'",
                        key, cur_node
                    ))
                })?;
            cur_node = resolve_input_ref(nodes, next_ref)?;
        }
        return Ok(cur_node);
    }
    Err(NfuError::Lockfile(
        "flake.lock: invalid input reference type".to_string(),
    ))
}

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
    #[serde(rename = "last-known-good")]
    LastKnownGood {
        locked: LockedSource,
        #[serde(rename = "approvedCommit", default, skip_serializing_if = "Option::is_none")]
        approved_commit: Option<String>,
    },
}

impl OverrideSource {
    pub fn display_label(&self) -> String {
        match self {
            Self::Input { input } => input.clone(),
            Self::LastKnownGood { locked, .. } => {
                format!("last-known-good ({})", locked.short_rev())
            }
        }
    }

    pub fn short_label(&self) -> &str {
        match self {
            Self::Input { input } => {
                if input == "nixpkgs-stable" {
                    "stable"
                } else {
                    input.as_str()
                }
            }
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
    pub version: i64,
    pub overrides: BTreeMap<String, OverrideEntry>,
    pub targets: BTreeMap<String, BTreeMap<String, OverrideEntry>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RawTargetOverrides {
    #[serde(default)]
    overrides: BTreeMap<String, OverrideEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RawNfuLock {
    #[serde(default)]
    overrides: BTreeMap<String, OverrideEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    targets: BTreeMap<String, RawTargetOverrides>,
    #[serde(default)]
    version: i64,
}

impl FromStr for NfuLock {
    type Err = NfuError;

    fn from_str(raw: &str) -> Result<Self> {
        let parsed: RawNfuLock = serde_json::from_str(raw)?;
        if parsed.version != 1 {
            return Err(NfuError::Lockfile(format!(
                "nfu.lock: unsupported version {} (expected 1)",
                parsed.version
            )));
        }
        let targets = parsed
            .targets
            .into_iter()
            .map(|(name, t)| (name, t.overrides))
            .collect();
        Ok(Self {
            version: parsed.version,
            overrides: parsed.overrides,
            targets,
        })
    }
}

impl NfuLock {
    pub fn empty() -> Self {
        Self {
            version: 1,
            overrides: BTreeMap::new(),
            targets: BTreeMap::new(),
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::empty());
        }
        let content = fs::read_to_string(path).map_err(|e| NfuError::io("read", path, e))?;
        content.parse()
    }

    pub fn to_pretty_string(&self) -> String {
        let raw = RawNfuLock {
            overrides: self.overrides.clone(),
            targets: self
                .targets
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        RawTargetOverrides {
                            overrides: v.clone(),
                        },
                    )
                })
                .collect(),
            version: self.version,
        };
        let mut out = serde_json::to_string_pretty(&raw).expect("NfuLock JSON serialization");
        out.push('\n');
        out
    }

    pub fn effective_overrides(&self, target: &str) -> BTreeMap<String, OverrideEntry> {
        let mut merged = self.overrides.clone();
        if let Some(t_ov) = self.targets.get(target) {
            for (k, v) in t_ov {
                merged.insert(k.clone(), v.clone());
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

    pub fn semantic_overrides_eq(
        a: &BTreeMap<String, OverrideEntry>,
        b: &BTreeMap<String, OverrideEntry>,
    ) -> bool {
        if a.len() != b.len() {
            return false;
        }
        a.iter()
            .all(|(k, va)| b.get(k).map(|vb| va.semantic_eq(vb)).unwrap_or(false))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransitionKind {
    Opened,
    Kept,
    Switched,
    Removed,
}

impl TransitionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Kept => "kept",
            Self::Switched => "switched",
            Self::Removed => "removed",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverrideTransition {
    pub package: String,
    pub kind: TransitionKind,
    pub from: String,
    pub to: String,
    pub reason: String,
}

pub fn diff_transitions(
    old: &BTreeMap<String, OverrideEntry>,
    new: &BTreeMap<String, OverrideEntry>,
) -> Vec<OverrideTransition> {
    let mut all_pkgs = BTreeSet::new();
    for k in old.keys() {
        all_pkgs.insert(k.clone());
    }
    for k in new.keys() {
        all_pkgs.insert(k.clone());
    }

    let mut out = Vec::new();
    for pkg in all_pkgs {
        match (old.get(&pkg), new.get(&pkg)) {
            (None, Some(n)) => out.push(OverrideTransition {
                package: pkg,
                kind: TransitionKind::Opened,
                from: "primary".to_string(),
                to: n.source.display_label(),
                reason: if n.detail.is_empty() {
                    n.reason.display_label().to_string()
                } else {
                    n.detail.clone()
                },
            }),
            (Some(o), None) => out.push(OverrideTransition {
                package: pkg,
                kind: TransitionKind::Removed,
                from: o.source.display_label(),
                to: "primary".to_string(),
                reason: "primary package passes validation again".to_string(),
            }),
            (Some(o), Some(n)) => {
                let kind = if o.source == n.source {
                    TransitionKind::Kept
                } else {
                    TransitionKind::Switched
                };
                out.push(OverrideTransition {
                    package: pkg,
                    kind,
                    from: o.source.display_label(),
                    to: n.source.display_label(),
                    reason: if n.detail.is_empty() {
                        n.reason.display_label().to_string()
                    } else {
                        n.detail.clone()
                    },
                });
            }
            (None, None) => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_aliased_nixpkgs_node_and_restores_bfs() {
        let base_str = r#"{
          "nodes": {
            "root": { "inputs": { "nixpkgs": "nixpkgs_3", "other": "other" } },
            "nixpkgs_3": {
              "inputs": { "child": "child_a" },
              "locked": { "type": "github", "owner": "nixos", "repo": "nixpkgs", "rev": "aaaa", "narHash": "sha256-aaa" }
            },
            "child_a": { "locked": { "type": "github", "owner": "o", "repo": "r", "rev": "1111", "narHash": "sha256-111" } },
            "other": { "locked": { "type": "github", "owner": "o", "repo": "other", "rev": "oooo", "narHash": "sha256-ooo" } }
          },
          "root": "root",
          "version": 7
        }"#;
        let cur_str = r#"{
          "nodes": {
            "root": { "inputs": { "nixpkgs": "nixpkgs_3", "other": "other" } },
            "nixpkgs_3": {
              "inputs": { "child": "child_a" },
              "locked": { "type": "github", "owner": "nixos", "repo": "nixpkgs", "rev": "bbbb", "narHash": "sha256-bbb" }
            },
            "child_a": { "locked": { "type": "github", "owner": "o", "repo": "r", "rev": "2222", "narHash": "sha256-222" } },
            "other": { "locked": { "type": "github", "owner": "o", "repo": "other", "rev": "pppp", "narHash": "sha256-ppp" } }
          },
          "root": "root",
          "version": 7
        }"#;
        let base = FlakeLock::from_str(base_str).unwrap();
        let cur = FlakeLock::from_str(cur_str).unwrap();
        assert_eq!(cur.root_input_rev("nixpkgs").as_deref(), Some("bbbb"));
        let restored = cur.restore_input_from(&base, "nixpkgs").unwrap();
        assert_eq!(restored.root_input_rev("nixpkgs").as_deref(), Some("aaaa"));
        assert_eq!(restored.root_input_rev("other").as_deref(), Some("pppp"));
    }

    #[test]
    fn nfu_lock_roundtrip_preserves_schema() {
        let mut lock = NfuLock::empty();
        assert_eq!(
            lock.to_pretty_string(),
            "{\n  \"overrides\": {},\n  \"version\": 1\n}\n"
        );
        lock.overrides.insert(
            "qutebrowser".to_string(),
            OverrideEntry {
                source: OverrideSource::Input {
                    input: "nixpkgs-stable".to_string(),
                },
                reason: OverrideReason::CacheMiss,
                detail: "nixpkgs requires local build".to_string(),
                candidate_nixpkgs_rev: Some("rev-123".to_string()),
            },
        );
        let reparsed = NfuLock::from_str(&lock.to_pretty_string()).unwrap();
        assert_eq!(lock, reparsed);
    }
}
