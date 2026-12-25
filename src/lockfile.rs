use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;

use crate::error::{NfuError, Result};
use crate::json::{self, JsonValue};

const ALLOWED_LOCKED_FIELDS: &[&str] = &[
    "type", "owner", "repo", "rev", "narHash", "url", "host", "dir", "ref",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedSource {
    pub fields: BTreeMap<String, String>,
}

impl LockedSource {
    pub fn from_json(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| NfuError::Lockfile("locked source must be a JSON object".to_string()))?;
        let mut fields = BTreeMap::new();
        for &key in ALLOWED_LOCKED_FIELDS {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                if !s.is_empty() {
                    fields.insert(key.to_string(), s.to_string());
                }
            }
        }
        if !fields.contains_key("type") || !fields.contains_key("narHash") {
            return Err(NfuError::Lockfile(
                "locked source must contain non-empty 'type' and 'narHash'".to_string(),
            ));
        }
        Ok(Self { fields })
    }

    pub fn to_json(&self) -> JsonValue {
        let mut map = BTreeMap::new();
        for (k, v) in &self.fields {
            map.insert(k.clone(), JsonValue::String(v.clone()));
        }
        JsonValue::Object(map)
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
    raw: JsonValue,
}

impl FlakeLock {
    pub fn from_str(content: &str) -> Result<Self> {
        let raw = json::parse(content).map_err(NfuError::Lockfile)?;
        if raw.get("nodes").and_then(|v| v.as_object()).is_none() {
            return Err(NfuError::Lockfile(
                "flake.lock: missing 'nodes' object".to_string(),
            ));
        }
        Ok(Self { raw })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path).map_err(|e| NfuError::io("read", path, e))?;
        Self::from_str(&content)
    }

    pub fn to_pretty_string(&self) -> String {
        self.raw.to_pretty_string()
    }

    pub fn root_input_names(&self) -> Vec<String> {
        let Some(nodes) = self.raw.get("nodes").and_then(|v| v.as_object()) else {
            return Vec::new();
        };
        let Some(root) = nodes.get("root").and_then(|v| v.as_object()) else {
            return Vec::new();
        };
        let Some(inputs) = root.get("inputs").and_then(|v| v.as_object()) else {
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
            .and_then(|v| v.as_object())
            .ok_or_else(|| NfuError::Lockfile("flake.lock: missing 'nodes'".to_string()))?;
        let root_inputs = nodes
            .get("root")
            .and_then(|v| v.get("inputs"))
            .and_then(|v| v.as_object())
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
            .and_then(|v| v.as_object())
            .ok_or_else(|| NfuError::Lockfile("baseline flake.lock missing 'nodes'".to_string()))?;
        let base_root_inputs = base_nodes
            .get("root")
            .and_then(|v| v.get("inputs"))
            .and_then(|v| v.as_object())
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
            if let Some(child_inputs) = node.get("inputs").and_then(|v| v.as_object()) {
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
            .and_then(|v| v.as_object_mut())
            .ok_or_else(|| NfuError::Lockfile("flake.lock missing 'nodes'".to_string()))?;

        for node_name in &seen {
            if let Some(base_node) = base_nodes.get(node_name) {
                cur_nodes.insert(node_name.clone(), base_node.clone());
            }
        }

        let cur_root_inputs = cur_nodes
            .get_mut("root")
            .and_then(|v| v.as_object_mut())
            .and_then(|o| o.get_mut("inputs"))
            .and_then(|v| v.as_object_mut())
            .ok_or_else(|| {
                NfuError::Lockfile("flake.lock missing 'nodes.root.inputs'".to_string())
            })?;
        cur_root_inputs.insert(input_name.to_string(), base_ref);

        Ok(FlakeLock { raw: updated })
    }
}

fn resolve_input_ref(
    nodes: &BTreeMap<String, JsonValue>,
    ref_val: &JsonValue,
) -> Result<String> {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverrideReason {
    CacheMiss,
    BuildFailure,
    EvalFailure,
}

impl OverrideReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CacheMiss => "cache-miss",
            Self::BuildFailure => "build-failure",
            Self::EvalFailure => "eval-failure",
        }
    }

    pub fn display_label(&self) -> &'static str {
        match self {
            Self::CacheMiss => "Cache miss",
            Self::BuildFailure => "Build failure",
            Self::EvalFailure => "Eval failure",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "cache-miss" => Ok(Self::CacheMiss),
            "build-failure" => Ok(Self::BuildFailure),
            "eval-failure" => Ok(Self::EvalFailure),
            other => Err(NfuError::Lockfile(format!(
                "unknown override reason '{}'",
                other
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverrideSource {
    Input {
        input: String,
    },
    LastKnownGood {
        locked: LockedSource,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideEntry {
    pub source: OverrideSource,
    pub reason: OverrideReason,
    pub detail: String,
    pub candidate_nixpkgs_rev: Option<String>,
}

impl OverrideEntry {
    pub fn from_json(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| NfuError::Lockfile("nfu.lock override entry must be an object".to_string()))?;
        let source_kind = obj
            .get("source")
            .and_then(|v| v.as_str())
            .ok_or_else(|| NfuError::Lockfile("nfu.lock override missing 'source'".to_string()))?;
        let source = match source_kind {
            "input" => {
                let input = obj
                    .get("input")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        NfuError::Lockfile("nfu.lock input override missing 'input'".to_string())
                    })?
                    .to_string();
                OverrideSource::Input { input }
            }
            "last-known-good" => {
                let locked_val = obj.get("locked").ok_or_else(|| {
                    NfuError::Lockfile(
                        "nfu.lock last-known-good override missing 'locked'".to_string(),
                    )
                })?;
                let locked = LockedSource::from_json(locked_val)?;
                let approved_commit = obj
                    .get("approvedCommit")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                OverrideSource::LastKnownGood {
                    locked,
                    approved_commit,
                }
            }
            other => {
                return Err(NfuError::Lockfile(format!(
                    "nfu.lock unsupported source '{}'",
                    other
                )))
            }
        };

        let reason = obj
            .get("reason")
            .and_then(|v| v.as_str())
            .map(OverrideReason::parse)
            .transpose()?
            .unwrap_or(OverrideReason::BuildFailure);
        let detail = obj
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let candidate_nixpkgs_rev = obj
            .get("candidateNixpkgsRev")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        Ok(Self {
            source,
            reason,
            detail,
            candidate_nixpkgs_rev,
        })
    }

    pub fn to_json(&self) -> JsonValue {
        let mut map = BTreeMap::new();
        match &self.source {
            OverrideSource::Input { input } => {
                map.insert("source".to_string(), JsonValue::String("input".to_string()));
                map.insert("input".to_string(), JsonValue::String(input.clone()));
            }
            OverrideSource::LastKnownGood {
                locked,
                approved_commit,
            } => {
                map.insert(
                    "source".to_string(),
                    JsonValue::String("last-known-good".to_string()),
                );
                map.insert("locked".to_string(), locked.to_json());
                if let Some(commit) = approved_commit {
                    map.insert(
                        "approvedCommit".to_string(),
                        JsonValue::String(commit.clone()),
                    );
                }
            }
        }
        map.insert(
            "reason".to_string(),
            JsonValue::String(self.reason.as_str().to_string()),
        );
        if !self.detail.is_empty() {
            map.insert("detail".to_string(), JsonValue::String(self.detail.clone()));
        }
        if let Some(rev) = &self.candidate_nixpkgs_rev {
            map.insert(
                "candidateNixpkgsRev".to_string(),
                JsonValue::String(rev.clone()),
            );
        }
        JsonValue::Object(map)
    }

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

impl NfuLock {
    pub fn empty() -> Self {
        Self {
            version: 1,
            overrides: BTreeMap::new(),
            targets: BTreeMap::new(),
        }
    }

    pub fn from_str(raw: &str) -> Result<Self> {
        let val = json::parse(raw).map_err(NfuError::Lockfile)?;
        let obj = val
            .as_object()
            .ok_or_else(|| NfuError::Lockfile("nfu.lock must be a JSON object".to_string()))?;
        let version = obj.get("version").and_then(|v| v.as_i64()).unwrap_or(0);
        if version != 1 {
            return Err(NfuError::Lockfile(format!(
                "nfu.lock: unsupported version {} (expected 1)",
                version
            )));
        }

        let mut overrides = BTreeMap::new();
        if let Some(ov_obj) = obj.get("overrides").and_then(|v| v.as_object()) {
            for (pkg, entry) in ov_obj {
                overrides.insert(pkg.clone(), OverrideEntry::from_json(entry)?);
            }
        }

        let mut targets = BTreeMap::new();
        if let Some(t_obj) = obj.get("targets").and_then(|v| v.as_object()) {
            for (t_name, t_val) in t_obj {
                let mut t_overrides = BTreeMap::new();
                if let Some(ov) = t_val.get("overrides").and_then(|v| v.as_object()) {
                    for (pkg, entry) in ov {
                        t_overrides.insert(pkg.clone(), OverrideEntry::from_json(entry)?);
                    }
                }
                targets.insert(t_name.clone(), t_overrides);
            }
        }

        Ok(Self {
            version,
            overrides,
            targets,
        })
    }

    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::empty());
        }
        let content = fs::read_to_string(path).map_err(|e| NfuError::io("read", path, e))?;
        Self::from_str(&content)
    }

    pub fn to_pretty_string(&self) -> String {
        let mut root = BTreeMap::new();
        root.insert("version".to_string(), JsonValue::Int(self.version));

        let mut ov_map = BTreeMap::new();
        for (pkg, entry) in &self.overrides {
            ov_map.insert(pkg.clone(), entry.to_json());
        }
        root.insert("overrides".to_string(), JsonValue::Object(ov_map));

        if !self.targets.is_empty() {
            let mut t_map = BTreeMap::new();
            for (t_name, t_ov) in &self.targets {
                let mut inner_ov = BTreeMap::new();
                for (pkg, entry) in t_ov {
                    inner_ov.insert(pkg.clone(), entry.to_json());
                }
                let mut target_obj = BTreeMap::new();
                target_obj.insert("overrides".to_string(), JsonValue::Object(inner_ov));
                t_map.insert(t_name.clone(), JsonValue::Object(target_obj));
            }
            root.insert("targets".to_string(), JsonValue::Object(t_map));
        }

        JsonValue::Object(root).to_pretty_string()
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

#[derive(Debug, Clone, PartialEq, Eq)]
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

#[derive(Debug, Clone)]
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
}
