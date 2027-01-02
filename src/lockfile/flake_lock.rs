use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use super::{LockfileError, Result};

pub(super) const ALLOWED_LOCKED_FIELDS: &[&str] = &[
    "type", "owner", "repo", "rev", "narHash", "url", "host", "dir", "ref", "path",
];

/// What changes the tree that Nix fetches from Git, which `narHash` is of.
pub(super) const ALLOWED_LOCKED_OPTIONS: &[&str] =
    &["submodules", "lfs", "exportIgnore", "shallow", "allRefs"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LockedSource {
    pub(crate) fields: BTreeMap<String, String>,
    pub(crate) options: BTreeMap<String, bool>,
}

impl Serialize for LockedSource {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let fields = self
            .fields
            .iter()
            .map(|(key, value)| (key, value.as_str().into()));
        let options = self
            .options
            .iter()
            .map(|(key, value)| (key, (*value).into()));
        let all: BTreeMap<&String, Value> = fields.chain(options).collect();
        all.serialize(serializer)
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
            if let Some(value) = raw.get(key).and_then(Value::as_str)
                && !value.is_empty()
            {
                fields.insert(key.to_string(), value.to_string());
            }
        }

        let options = ALLOWED_LOCKED_OPTIONS
            .iter()
            .filter_map(|&key| Some((key.to_string(), raw.get(key)?.as_bool()?)))
            .collect();

        if !fields.contains_key("type") || !fields.contains_key("narHash") {
            return Err(serde::de::Error::custom(
                "locked source must contain non-empty 'type' and 'narHash'",
            ));
        }

        let required_fields = match fields.get("type").map(String::as_str) {
            Some("github" | "gitlab" | "sourcehut") => &["owner", "repo", "rev"][..],
            Some("tarball") => &["url"][..],
            Some("git") => &["url", "rev"][..],
            Some("path") => &["path"][..],
            _ => &[],
        };
        for &required in required_fields {
            if !fields.contains_key(required) {
                return Err(serde::de::Error::custom(format!(
                    "locked source must include non-empty '{required}'"
                )));
            }
        }

        Ok(Self { fields, options })
    }
}

/// The `original` section of a node, or null if it has none.
#[derive(Debug, Clone)]
pub(crate) struct OriginalSource(Value);

impl OriginalSource {
    pub(crate) fn field(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    pub(crate) fn is_official_nixpkgs(&self) -> bool {
        is_official_nixpkgs(|key| self.field(key))
    }
}

fn is_official_nixpkgs<'a>(field: impl Fn(&str) -> Option<&'a str>) -> bool {
    let named = |key, name: &str| field(key).is_some_and(|value| value.eq_ignore_ascii_case(name));
    field("type") == Some("github")
        && named("owner", "NixOS")
        && named("repo", "nixpkgs")
        && field("host").is_none_or(|host| host == "github.com")
        && field("dir").is_none()
}

impl LockedSource {
    pub(crate) fn from_json(value: &Value) -> Result<Self> {
        Self::deserialize(value)
            .map_err(|error| LockfileError::Invalid(format!("invalid locked source: {error}")))
    }

    pub(crate) fn rev(&self) -> Option<&str> {
        self.fields.get("rev").map(String::as_str)
    }

    pub(crate) fn nar_hash(&self) -> Option<&str> {
        self.fields.get("narHash").map(String::as_str)
    }

    pub(crate) fn is_official_nixpkgs(&self) -> bool {
        is_official_nixpkgs(|key| self.fields.get(key).map(String::as_str))
    }

    pub(crate) fn short_rev(&self) -> &str {
        match self.rev() {
            Some(revision) => crate::shared::truncated(revision, 12),
            None => self.fields.get("narHash").map_or("unknown", String::as_str),
        }
    }

    /// How to show this source and `other`, which differs from it: by the
    /// revision if that tells them apart, or else by what does.
    pub(crate) fn labels_against(&self, other: &Self) -> [String; 2] {
        let both = [self, other];
        let short = both.map(Self::short_rev);
        if short[0] != short[1] {
            return short.map(str::to_owned);
        }
        let values = both.map(|source| serde_json::to_value(source).unwrap_or_default());
        let differing: Vec<&str> = [&["rev"], ALLOWED_LOCKED_FIELDS, ALLOWED_LOCKED_OPTIONS]
            .concat()
            .into_iter()
            .filter(|key| values[0].get(key) != values[1].get(key))
            .collect();
        // The revision or the hash says enough; the others only have a name.
        let key = ["rev", "narHash"]
            .into_iter()
            .find(|key| differing.contains(key));
        let shown = key.map_or(differing, |key| vec![key]);
        values.map(|value| {
            let parts = shown.iter().map(|key| match value.get(key) {
                Some(Value::String(text)) if ["rev", "narHash"].contains(key) => text.clone(),
                Some(Value::String(text)) => format!("{key}={text}"),
                Some(other) => format!("{key}={other}"),
                None => format!("no {key}"),
            });
            parts.collect::<Vec<_>>().join(", ")
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FlakeLock {
    raw: Value,
}

impl FromStr for FlakeLock {
    type Err = LockfileError;

    fn from_str(content: &str) -> Result<Self> {
        let raw: Value = serde_json::from_str(content)?;
        let nodes = raw.get("nodes").and_then(Value::as_object).ok_or_else(|| {
            LockfileError::Invalid("flake.lock: missing 'nodes' object".to_string())
        })?;
        if !raw
            .get("root")
            .and_then(Value::as_str)
            .and_then(|root| nodes.get(root))
            .is_some_and(Value::is_object)
        {
            return Err(LockfileError::Invalid(
                "flake.lock: missing root node".to_string(),
            ));
        }
        if !matches!(raw.get("version").and_then(Value::as_u64), Some(5..=7)) {
            return Err(LockfileError::Invalid(
                "flake.lock: unsupported or missing version".to_string(),
            ));
        }
        Ok(Self { raw })
    }
}

impl FlakeLock {
    pub(crate) fn empty() -> Self {
        Self {
            raw: serde_json::json!({ "nodes": { "root": {} }, "root": "root", "version": 7 }),
        }
    }

    fn root(&self) -> &str {
        // Parsing and rollback preserve the top-level root name.
        self.raw
            .get("root")
            .and_then(Value::as_str)
            .unwrap_or("root")
    }

    pub(crate) fn validate_graph(&self) -> Result<()> {
        let root = self
            .raw
            .get("root")
            .and_then(Value::as_str)
            .ok_or_else(|| LockfileError::Invalid("flake.lock: missing root name".into()))?;
        let nodes = self
            .raw
            .get("nodes")
            .and_then(Value::as_object)
            .ok_or_else(|| LockfileError::Invalid("flake.lock: missing nodes object".into()))?;
        verify_restored_graph(nodes, root, &[])
    }

    pub(crate) fn to_pretty_string(&self) -> Result<String> {
        let mut output = serde_json::to_string_pretty(&self.raw)?;
        output.push('\n');
        Ok(output)
    }

    pub(crate) fn root_input_names(&self) -> Vec<String> {
        let Some(nodes) = self.raw.get("nodes").and_then(Value::as_object) else {
            return Vec::new();
        };
        let Some(root) = nodes.get(self.root()).and_then(Value::as_object) else {
            return Vec::new();
        };
        let Some(inputs) = root.get("inputs").and_then(Value::as_object) else {
            return Vec::new();
        };
        inputs.keys().cloned().collect()
    }

    /// Resolves the actual node name for a root input and follows `follows`
    /// paths and aliases.
    pub(crate) fn resolve_root_input_node(&self, input_name: &str) -> Result<String> {
        let nodes = self
            .raw
            .get("nodes")
            .and_then(Value::as_object)
            .ok_or_else(|| LockfileError::Invalid("flake.lock: missing 'nodes'".to_string()))?;
        let root_inputs = nodes
            .get(self.root())
            .and_then(|value| value.get("inputs"))
            .and_then(Value::as_object)
            .ok_or_else(|| {
                LockfileError::Invalid("flake.lock: missing 'nodes.root.inputs'".to_string())
            })?;
        let reference = root_inputs.get(input_name).ok_or_else(|| {
            LockfileError::Invalid(format!("input '{input_name}' not found in flake.lock"))
        })?;
        resolve_input_ref(nodes, self.root(), reference)
    }

    fn root_input_node(&self, input_name: &str) -> Result<&Value> {
        let name = self.resolve_root_input_node(input_name)?;
        self.raw
            .get("nodes")
            .and_then(|nodes| nodes.get(&name))
            .ok_or_else(|| {
                LockfileError::Invalid(format!(
                    "flake.lock: missing node '{name}' for input '{input_name}'"
                ))
            })
    }

    pub(crate) fn root_input_origin(
        &self,
        input_name: &str,
    ) -> Result<(OriginalSource, LockedSource)> {
        let original = self.root_input_node(input_name)?.get("original");
        Ok((
            OriginalSource(original.cloned().unwrap_or_default()),
            self.root_input_locked(input_name)?,
        ))
    }

    pub(crate) fn root_input_locked(&self, input_name: &str) -> Result<LockedSource> {
        let locked = self
            .root_input_node(input_name)?
            .get("locked")
            .ok_or_else(|| {
                LockfileError::Invalid(format!(
                    "flake.lock: input '{input_name}' has no 'locked' section"
                ))
            })?;
        LockedSource::from_json(locked)
    }

    #[cfg(test)]
    pub(crate) fn root_input_rev(&self, input_name: &str) -> Option<String> {
        self.root_input_locked(input_name)
            .ok()
            .and_then(|locked| locked.rev().map(str::to_string))
    }

    /// What `rollback --input` would restore for one root input: the locked
    /// sources of its node and of the nodes it owns, and where its `follows`
    /// point. Node names don't count. `None` if there is no such input.
    pub(crate) fn input_pins(&self, input_name: &str) -> Result<Option<Vec<(String, Value)>>> {
        let Some(nodes) = self.raw.get("nodes").and_then(Value::as_object) else {
            return Ok(None);
        };
        let Some(reference) = nodes
            .get(self.root())
            .and_then(|root| root.get("inputs"))
            .and_then(|inputs| inputs.get(input_name))
        else {
            return Ok(None);
        };

        let mut pins = Vec::new();
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::from([(input_name.to_string(), reference)]);
        while let Some((path, reference)) = queue.pop_front() {
            let Some(node_name) = reference.as_str() else {
                pins.push((path, reference.clone()));
                continue;
            };
            let node = nodes.get(node_name).ok_or_else(|| {
                LockfileError::Invalid(format!("flake.lock: missing node '{node_name}'"))
            })?;
            if seen.insert(node_name)
                && let Some(inputs) = node.get("inputs").and_then(Value::as_object)
            {
                queue.extend(
                    inputs
                        .iter()
                        .map(|(name, child)| (format!("{path}/{name}"), child)),
                );
            }
            pins.push((path, node.get("locked").cloned().unwrap_or(Value::Null)));
        }
        Ok(Some(pins))
    }

    /// Restores one root input and all transitive nodes reachable from it in
    /// `baseline`, renaming colliding node keys to preserve sibling root inputs
    /// and validating all `follows` references before returning.
    pub(crate) fn restore_input_from(&self, baseline: &Self, input_name: &str) -> Result<Self> {
        let base_nodes = baseline
            .raw
            .get("nodes")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                LockfileError::Invalid("baseline flake.lock missing 'nodes'".to_string())
            })?;
        let base_root_inputs = base_nodes
            .get(baseline.root())
            .and_then(|value| value.get("inputs"))
            .and_then(Value::as_object)
            .ok_or_else(|| {
                LockfileError::Invalid(
                    "baseline flake.lock missing 'nodes.root.inputs'".to_string(),
                )
            })?;
        let base_ref = base_root_inputs
            .get(input_name)
            .ok_or_else(|| {
                LockfileError::Invalid(format!(
                    "input '{input_name}' not found in baseline flake.lock"
                ))
            })?
            .clone();

        let current_nodes_ref = self
            .raw
            .get("nodes")
            .and_then(Value::as_object)
            .ok_or_else(|| LockfileError::Invalid("flake.lock missing 'nodes'".to_string()))?;
        let current_root_inputs_ref = current_nodes_ref
            .get(self.root())
            .and_then(|value| value.get("inputs"))
            .and_then(Value::as_object)
            .ok_or_else(|| {
                LockfileError::Invalid("flake.lock missing 'nodes.root.inputs'".to_string())
            })?;

        let mut sibling_targets: Vec<(String, String, Value)> = Vec::new();
        for (root_key, root_ref) in current_root_inputs_ref {
            if root_key == input_name {
                continue;
            }
            let resolved = resolve_input_ref(current_nodes_ref, self.root(), root_ref)?;
            let node_value = current_nodes_ref
                .get(&resolved)
                .ok_or_else(|| {
                    LockfileError::Invalid(format!(
                        "flake.lock: missing node '{resolved}' for input '{root_key}'"
                    ))
                })?
                .clone();
            sibling_targets.push((root_key.clone(), resolved, node_value));
        }

        let protected =
            collect_protected_nodes(current_nodes_ref, self.root(), &sibling_targets, input_name)?;

        let mut updated = self.raw.clone();
        let updated_nodes = updated
            .as_object_mut()
            .and_then(|object| object.get_mut("nodes"))
            .and_then(Value::as_object_mut)
            .ok_or_else(|| LockfileError::Invalid("flake.lock missing 'nodes'".to_string()))?;

        if let Some(start_node) = base_ref.as_str() {
            let mut seen = BTreeSet::new();
            let mut queue = VecDeque::new();
            queue.push_back(start_node.to_string());
            while let Some(node_name) = queue.pop_front() {
                if !seen.insert(node_name.clone()) {
                    continue;
                }
                let node = base_nodes.get(&node_name).ok_or_else(|| {
                    LockfileError::Invalid(format!(
                        "missing node '{node_name}' in baseline flake.lock"
                    ))
                })?;
                if let Some(child_inputs) = node.get("inputs").and_then(Value::as_object) {
                    for child_ref in child_inputs.values() {
                        if let Some(child_name) = child_ref.as_str()
                            && !seen.contains(child_name)
                        {
                            queue.push_back(child_name.to_string());
                        }
                    }
                }
            }

            let mut rename_map = BTreeMap::new();
            let mut allocated = BTreeSet::new();
            for node_name in &seen {
                if protected.contains(node_name) {
                    let fresh =
                        allocate_fresh_node_key(node_name, updated_nodes, &allocated, &seen);
                    allocated.insert(fresh.clone());
                    rename_map.insert(node_name.clone(), fresh);
                }
            }

            for node_name in &seen {
                if let Some(base_node) = base_nodes.get(node_name) {
                    let target_key = rename_map.get(node_name).unwrap_or(node_name).clone();
                    let rewritten = rewrite_node_string_edges(base_node, &rename_map);
                    updated_nodes.insert(target_key, rewritten);
                }
            }

            let new_root_target = rename_map
                .get(start_node)
                .map_or_else(|| start_node.to_string(), Clone::clone);
            let updated_root_inputs = updated_nodes
                .get_mut(self.root())
                .and_then(Value::as_object_mut)
                .and_then(|object| object.get_mut("inputs"))
                .and_then(Value::as_object_mut)
                .ok_or_else(|| {
                    LockfileError::Invalid("flake.lock missing 'nodes.root.inputs'".to_string())
                })?;
            updated_root_inputs.insert(input_name.to_string(), Value::String(new_root_target));
        } else if base_ref.is_array() {
            let updated_root_inputs = updated_nodes
                .get_mut(self.root())
                .and_then(Value::as_object_mut)
                .and_then(|object| object.get_mut("inputs"))
                .and_then(Value::as_object_mut)
                .ok_or_else(|| {
                    LockfileError::Invalid("flake.lock missing 'nodes.root.inputs'".to_string())
                })?;
            updated_root_inputs.insert(input_name.to_string(), base_ref);
        } else {
            return Err(LockfileError::Invalid(
                "baseline flake.lock: invalid input reference type".to_string(),
            ));
        }

        verify_restored_graph(updated_nodes, self.root(), &sibling_targets)?;

        Ok(Self { raw: updated })
    }
}

fn collect_protected_nodes(
    nodes: &Map<String, Value>,
    root: &str,
    sibling_targets: &[(String, String, Value)],
    restored_input: &str,
) -> Result<BTreeSet<String>> {
    let mut protected = BTreeSet::from([root.to_string()]);
    let mut queue = VecDeque::new();
    for (_, start_node, _) in sibling_targets {
        if protected.insert(start_node.clone()) {
            queue.push_back(start_node.clone());
        }
    }
    while let Some(node_name) = queue.pop_front() {
        let Some(node) = nodes.get(&node_name) else {
            continue;
        };
        let Some(child_inputs) = node.get("inputs").and_then(Value::as_object) else {
            continue;
        };
        for child_ref in child_inputs.values() {
            if let Some(child_name) = child_ref.as_str() {
                if protected.insert(child_name.to_string()) {
                    queue.push_back(child_name.to_string());
                }
            } else if let Some(path) = child_ref.as_array()
                && path.first().and_then(Value::as_str) != Some(restored_input)
            {
                let target = resolve_input_ref(nodes, root, child_ref)?;
                if protected.insert(target.clone()) {
                    queue.push_back(target);
                }
            }
        }
    }
    Ok(protected)
}

fn allocate_fresh_node_key(
    base_key: &str,
    existing_nodes: &Map<String, Value>,
    allocated: &BTreeSet<String>,
    seen: &BTreeSet<String>,
) -> String {
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base_key}_{suffix}");
        if !existing_nodes.contains_key(&candidate)
            && !allocated.contains(&candidate)
            && !seen.contains(&candidate)
        {
            return candidate;
        }
        suffix += 1;
    }
}

fn rewrite_node_string_edges(node: &Value, rename_map: &BTreeMap<String, String>) -> Value {
    let mut cloned = node.clone();
    if let Some(inputs) = cloned
        .as_object_mut()
        .and_then(|obj| obj.get_mut("inputs"))
        .and_then(Value::as_object_mut)
    {
        for value in inputs.values_mut() {
            if let Some(target) = value.as_str()
                && let Some(renamed) = rename_map.get(target)
            {
                *value = Value::String(renamed.clone());
            }
        }
    }
    cloned
}

fn verify_restored_graph(
    nodes: &Map<String, Value>,
    root: &str,
    sibling_targets: &[(String, String, Value)],
) -> Result<()> {
    let root_node = nodes
        .get(root)
        .ok_or_else(|| LockfileError::Invalid(format!("flake.lock: missing root node '{root}'")))?;
    let Some(root_inputs) = node_inputs(root_node)? else {
        return Ok(());
    };

    let mut sibling_map: BTreeMap<&str, &Value> = BTreeMap::new();
    for (name, _, prev_value) in sibling_targets {
        sibling_map.insert(name.as_str(), prev_value);
    }

    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for (root_key, root_ref) in root_inputs {
        let resolved = resolve_input_ref(nodes, root, root_ref)?;
        let node_val = nodes.get(&resolved).ok_or_else(|| {
            LockfileError::Invalid(format!(
                "flake.lock: missing node '{resolved}' for input '{root_key}'"
            ))
        })?;
        if let Some(prev_val) = sibling_map.get(root_key.as_str())
            && node_val != *prev_val
        {
            return Err(LockfileError::Invalid(format!(
                "restoring input would alter sibling input '{root_key}' via node '{resolved}'"
            )));
        }
        if visited.insert(resolved.clone()) {
            queue.push_back(resolved);
        }
    }

    while let Some(node_name) = queue.pop_front() {
        let node = nodes.get(&node_name).ok_or_else(|| {
            LockfileError::Invalid(format!("flake.lock: missing node '{node_name}'"))
        })?;
        let Some(child_inputs) = node_inputs(node)? else {
            continue;
        };
        for child_ref in child_inputs.values() {
            let target = resolve_input_ref(nodes, root, child_ref)?;
            if !nodes.contains_key(&target) {
                return Err(LockfileError::Invalid(format!(
                    "flake.lock: broken follows reference to missing node '{target}' from '{node_name}'"
                )));
            }
            if visited.insert(target.clone()) {
                queue.push_back(target);
            }
        }
    }

    Ok(())
}

fn node_inputs(node: &Value) -> Result<Option<&Map<String, Value>>> {
    if !node.is_object() {
        return Err(LockfileError::Invalid(
            "flake.lock: expected a node object".to_string(),
        ));
    }
    node.get("inputs")
        .map(|inputs| {
            inputs.as_object().ok_or_else(|| {
                LockfileError::Invalid("flake.lock: node inputs must be an object".to_string())
            })
        })
        .transpose()
}

fn resolve_input_ref(nodes: &Map<String, Value>, root: &str, reference: &Value) -> Result<String> {
    resolve_input_ref_inner(nodes, root, reference, &mut BTreeSet::new())
}

fn resolve_input_ref_inner(
    nodes: &Map<String, Value>,
    root: &str,
    reference: &Value,
    active: &mut BTreeSet<(String, String)>,
) -> Result<String> {
    if let Some(name) = reference.as_str() {
        return Ok(name.to_string());
    }
    if let Some(path) = reference.as_array() {
        let mut current_node = root.to_string();
        for step in path {
            let key = step.as_str().ok_or_else(|| {
                LockfileError::Invalid("flake.lock: non-string follows path step".to_string())
            })?;
            let edge = (current_node.clone(), key.to_string());
            if !active.insert(edge.clone()) {
                return Err(LockfileError::Invalid(format!(
                    "flake.lock: cyclic follows reference '{key}' from node '{current_node}'"
                )));
            }
            let next_ref = nodes
                .get(&current_node)
                .and_then(|node| node.get("inputs"))
                .and_then(|inputs| inputs.get(key))
                .ok_or_else(|| {
                    active.remove(&edge);
                    LockfileError::Invalid(format!(
                        "flake.lock: broken follows reference '{key}' from node '{current_node}'"
                    ))
                })?;
            let resolved = resolve_input_ref_inner(nodes, root, next_ref, active);
            active.remove(&edge);
            current_node = resolved?;
        }
        return Ok(current_node);
    }
    Err(LockfileError::Invalid(
        "flake.lock: invalid input reference type".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn input_pins_ignore_node_names_and_see_owned_nodes_and_follows() {
        let pins = |child_node: &str, child_rev: &str, follows: &str| {
            let raw = serde_json::json!({
                "root": "root",
                "version": 7,
                "nodes": {
                    "root": {"inputs": {"a": "a", "b": "b"}},
                    "a": {
                        "locked": {"rev": "a1"},
                        "inputs": {"child": child_node, "shared": [follows]},
                    },
                    child_node: {"locked": {"rev": child_rev}},
                    "b": {"locked": {"rev": "b1"}},
                },
            });
            raw.to_string()
                .parse::<super::FlakeLock>()
                .unwrap()
                .input_pins("a")
                .unwrap()
        };
        let base = pins("child", "c1", "b");
        assert!(base.is_some());
        assert_eq!(pins("child_2", "c1", "b"), base);
        assert_ne!(pins("child", "c2", "b"), base);
        assert_ne!(pins("child", "c1", "elsewhere"), base);
    }

    use super::*;

    fn source_json(source: &str) -> Value {
        serde_json::from_str(source).expect("valid JSON")
    }

    #[test]
    fn validates_git_locked_source_fields() {
        let missing_rev = source_json(
            r#"{"type":"github","owner":"nixos","repo":"nixpkgs","narHash":"sha256-a"}"#,
        );
        let error = LockedSource::from_json(&missing_rev).expect_err("rev is required");
        assert!(error.to_string().contains("'rev'"));
    }

    #[test]
    fn validates_tarball_locked_source_url() {
        let missing_url = source_json(r#"{"type":"tarball","narHash":"sha256-a"}"#);
        let error = LockedSource::from_json(&missing_url).expect_err("url is required");
        assert!(error.to_string().contains("'url'"));
    }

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
        let current_str = r#"{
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
        let baseline = FlakeLock::from_str(base_str).expect("valid baseline");
        let current = FlakeLock::from_str(current_str).expect("valid current");
        assert_eq!(current.root_input_rev("nixpkgs").as_deref(), Some("bbbb"));
        let restored = current
            .restore_input_from(&baseline, "nixpkgs")
            .expect("restore input");
        assert_eq!(restored.root_input_rev("nixpkgs").as_deref(), Some("aaaa"));
        assert_eq!(restored.root_input_rev("other").as_deref(), Some("pppp"));
    }

    #[test]
    fn labels_tell_two_sources_apart() {
        let base = serde_json::json!({
            "type": "git", "url": "https://example.org/a", "ref": "main",
            "rev": "0123456789abcdef", "narHash": "sha256-a="
        });
        let source = |key: &str, value: Value| {
            let mut source = base.clone();
            source[key] = value;
            LockedSource::from_json(&source).expect("valid source")
        };
        let old = LockedSource::from_json(&base).expect("valid source");
        for (key, value, expected) in [
            ("rev", "ff".into(), ["0123456789ab", "ff"]),
            (
                "rev",
                "0123456789abffff".into(),
                ["0123456789abcdef", "0123456789abffff"],
            ),
            ("narHash", "sha256-b=".into(), ["sha256-a=", "sha256-b="]),
            ("ref", "dev".into(), ["ref=main", "ref=dev"]),
            (
                "submodules",
                true.into(),
                ["no submodules", "submodules=true"],
            ),
        ] {
            assert_eq!(old.labels_against(&source(key, value)), expected);
        }
    }

    #[test]
    fn rejects_cyclic_follows_references_without_overflow() {
        let self_cycle = FlakeLock::from_str(
            r#"{
              "nodes": { "root": { "inputs": { "nixpkgs": ["nixpkgs"] } } },
              "root": "root",
              "version": 7
            }"#,
        )
        .expect("parses JSON");
        let err = self_cycle
            .resolve_root_input_node("nixpkgs")
            .expect_err("self-cycle must fail");
        assert!(err.to_string().contains("cyclic follows"), "{err}");

        let two_node_cycle = FlakeLock::from_str(
            r#"{
              "nodes": { "root": { "inputs": { "a": ["b"], "b": ["a"] } } },
              "root": "root",
              "version": 7
            }"#,
        )
        .expect("parses JSON");
        let err = two_node_cycle
            .resolve_root_input_node("a")
            .expect_err("2-node cycle must fail");
        assert!(err.to_string().contains("cyclic follows"), "{err}");

        let acyclic = FlakeLock::from_str(
            r#"{
              "nodes": {
                "root": { "inputs": { "a": ["b"], "b": "real" } },
                "real": { "locked": { "type": "github", "owner": "o", "repo": "r", "rev": "1234", "narHash": "sha256-x" } }
              },
              "root": "root",
              "version": 7
            }"#,
        )
        .expect("parses JSON");
        assert_eq!(acyclic.resolve_root_input_node("a").unwrap(), "real");
    }

    #[test]
    fn short_rev_handles_multibyte_utf8_without_panicking() {
        let mut fields = BTreeMap::new();
        fields.insert("type".to_string(), "github".to_string());
        fields.insert("owner".to_string(), "nixos".to_string());
        fields.insert("repo".to_string(), "nixpkgs".to_string());
        fields.insert("narHash".to_string(), "sha256-a".to_string());
        for rev in [
            "éééééééééé",
            "0123456789🦀abcdef",
            "abc",
            "0123456789abcdef",
        ] {
            fields.insert("rev".to_string(), rev.to_string());
            let source = LockedSource {
                fields: fields.clone(),
                options: BTreeMap::new(),
            };
            let short = source.short_rev();
            assert!(short.len() <= 12);
            assert!(rev.starts_with(short));
        }
    }

    #[test]
    fn restore_input_renames_colliding_nodes_and_preserves_siblings() {
        let base_str = r#"{
          "nodes": {
            "root": { "inputs": { "z": "common", "m": "mid", "other": "other" } },
            "common": { "locked": { "type": "github", "owner": "o", "repo": "common", "rev": "common-old", "narHash": "sha256-c-old" } },
            "mid": {
              "inputs": { "leaf": "leaf" },
              "locked": { "type": "github", "owner": "o", "repo": "mid", "rev": "mid-old", "narHash": "sha256-m-old" }
            },
            "leaf": { "locked": { "type": "github", "owner": "o", "repo": "leaf", "rev": "leaf-old", "narHash": "sha256-l-old" } },
            "other": { "locked": { "type": "github", "owner": "o", "repo": "other", "rev": "other-old", "narHash": "sha256-o-old" } }
          },
          "root": "root",
          "version": 7
        }"#;
        let current_str = r#"{
          "nodes": {
            "root": { "inputs": { "a": "a", "m": "m_cur", "other": "other", "z": "common_2" } },
            "a": {
              "inputs": { "common": "common", "mid": "mid", "leaf": "leaf" },
              "locked": { "type": "github", "owner": "o", "repo": "a", "rev": "a-cur", "narHash": "sha256-a-cur" }
            },
            "common": { "locked": { "type": "github", "owner": "o", "repo": "common", "rev": "common-distinct", "narHash": "sha256-c-dist" } },
            "common_2": { "locked": { "type": "github", "owner": "o", "repo": "common", "rev": "common-new", "narHash": "sha256-c-new" } },
            "m_cur": { "locked": { "type": "github", "owner": "o", "repo": "mid", "rev": "mid-cur", "narHash": "sha256-m-cur" } },
            "mid": {
              "inputs": { "leaf": "leaf" },
              "locked": { "type": "github", "owner": "o", "repo": "mid", "rev": "mid-distinct", "narHash": "sha256-m-dist" }
            },
            "leaf": { "locked": { "type": "github", "owner": "o", "repo": "leaf", "rev": "leaf-distinct", "narHash": "sha256-l-dist" } },
            "other": { "locked": { "type": "github", "owner": "o", "repo": "other", "rev": "other-cur", "narHash": "sha256-o-cur" } }
          },
          "root": "root",
          "version": 7
        }"#;

        let baseline = FlakeLock::from_str(base_str).unwrap();
        let current = FlakeLock::from_str(current_str).unwrap();

        // Single-hop collision: z -> common collides with a -> common (common_2 already taken).
        let restored_z = current.restore_input_from(&baseline, "z").unwrap();
        assert_eq!(
            restored_z.root_input_rev("z").as_deref(),
            Some("common-old")
        );
        assert_ne!(restored_z.resolve_root_input_node("z").unwrap(), "common");
        assert_eq!(
            restored_z.root_input_locked("a").unwrap(),
            current.root_input_locked("a").unwrap()
        );
        assert_eq!(
            restored_z.raw["nodes"]["common"]["locked"]["rev"],
            "common-distinct"
        );
        assert_eq!(
            restored_z.root_input_rev("other").as_deref(),
            Some("other-cur")
        );

        // Multi-hop collision: m -> mid -> leaf both collide with a's subgraph.
        let restored_m = restored_z.restore_input_from(&baseline, "m").unwrap();
        let m_node = restored_m.resolve_root_input_node("m").unwrap();
        assert_ne!(m_node, "mid");
        let m_leaf_key = restored_m.raw["nodes"][&m_node]["inputs"]["leaf"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(m_leaf_key, "leaf");
        assert_eq!(
            restored_m.raw["nodes"][&m_leaf_key]["locked"]["rev"],
            "leaf-old"
        );
        assert_eq!(
            restored_m.raw["nodes"]["mid"]["locked"]["rev"],
            "mid-distinct"
        );
        assert_eq!(
            restored_m.raw["nodes"]["leaf"]["locked"]["rev"],
            "leaf-distinct"
        );
    }

    #[test]
    fn restore_input_validates_follows_and_aborts_on_conflicts() {
        let base_broken_follows = FlakeLock::from_str(
            r#"{
              "nodes": {
                "root": { "inputs": { "z": "z" } },
                "z": {
                  "inputs": { "bad": ["removed_root"] },
                  "locked": { "type": "github", "owner": "o", "repo": "z", "rev": "z-old", "narHash": "sha256-z-old" }
                }
              },
              "root": "root",
              "version": 7
            }"#,
        )
        .unwrap();
        let current = FlakeLock::from_str(
            r#"{
              "nodes": {
                "root": { "inputs": { "a": "a", "z": "z" } },
                "a": {
                  "inputs": { "child": ["z", "child"] },
                  "locked": { "type": "github", "owner": "o", "repo": "a", "rev": "a-cur", "narHash": "sha256-a-cur" }
                },
                "z": {
                  "inputs": { "child": "z_child" },
                  "locked": { "type": "github", "owner": "o", "repo": "z", "rev": "z-cur", "narHash": "sha256-z-cur" }
                },
                "z_child": {
                  "locked": { "type": "github", "owner": "o", "repo": "c", "rev": "c-cur", "narHash": "sha256-c-cur" }
                }
              },
              "root": "root",
              "version": 7
            }"#,
        )
        .unwrap();

        let err = current
            .restore_input_from(&base_broken_follows, "z")
            .expect_err("broken follows in baseline must fail");
        assert!(err.to_string().contains("broken follows"), "{err}");

        let base_missing_child = FlakeLock::from_str(
            r#"{
              "nodes": {
                "root": { "inputs": { "z": "z" } },
                "z": {
                  "locked": { "type": "github", "owner": "o", "repo": "z", "rev": "z-old", "narHash": "sha256-z-old" }
                }
              },
              "root": "root",
              "version": 7
            }"#,
        )
        .unwrap();
        let err = current
            .restore_input_from(&base_missing_child, "z")
            .expect_err("sibling follows into missing child must fail");
        assert!(err.to_string().contains("broken follows"), "{err}");

        // Baseline z with follows = ["a"] succeeds when `a` exists in current flake.lock.
        let base_follows_a = FlakeLock::from_str(
            r#"{
              "nodes": {
                "root": { "inputs": { "z": ["a"] } }
              },
              "root": "root",
              "version": 7
            }"#,
        )
        .unwrap();
        let current_simple = FlakeLock::from_str(
            r#"{
              "nodes": {
                "root": { "inputs": { "a": "a", "z": "z" } },
                "a": { "locked": { "type": "github", "owner": "o", "repo": "a", "rev": "a-cur", "narHash": "sha256-a-cur" } },
                "z": { "locked": { "type": "github", "owner": "o", "repo": "z", "rev": "z-cur", "narHash": "sha256-z-cur" } }
              },
              "root": "root",
              "version": 7
            }"#,
        )
        .unwrap();
        let restored = current_simple
            .restore_input_from(&base_follows_a, "z")
            .expect("follows to existing current input must succeed");
        assert_eq!(restored.resolve_root_input_node("z").unwrap(), "a");
        assert_eq!(restored.root_input_rev("z").as_deref(), Some("a-cur"));
    }
}
