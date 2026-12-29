use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::lockfile::{FlakeLock, NfuLock, OverrideEntry};
use crate::policy::{EffectivePolicy, ManagedPackage};

use super::{RunAction, RunPhase, RunReport};

const VERSION: u32 = 2;
const UPDATE_CACHE_VERSION: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PreviewFingerprint {
    pub(super) head: String,
    pub(super) flake_lock: Option<String>,
    pub(super) override_lock: Option<String>,
    pub(super) source: String,
    pub(super) configuration: String,
    pub(super) target: String,
    pub(super) inputs: Vec<String>,
    pub(super) locked: bool,
    pub(super) history: Option<String>,
    pub(super) nix_settings: String,
}

impl PreviewFingerprint {
    pub(super) fn changed_categories(&self, current: &Self) -> Vec<&'static str> {
        [
            (self.head != current.head, "HEAD"),
            (self.flake_lock != current.flake_lock, "flake.lock"),
            (self.override_lock != current.override_lock, "override lock"),
            (self.source != current.source, "tracked source"),
            (self.configuration != current.configuration, "configuration"),
            (self.target != current.target, "target"),
            (self.inputs != current.inputs, "input selection"),
            (self.locked != current.locked, "refresh mode"),
            (self.history != current.history, "history"),
            (self.nix_settings != current.nix_settings, "Nix settings"),
        ]
        .into_iter()
        .filter_map(|(changed, name)| changed.then_some(name))
        .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateCacheFingerprint {
    pub(super) flake_lock: String,
    pub(super) override_lock: String,
    pub(super) source_tree: String,
    pub(super) configuration: String,
    pub(super) target: String,
    pub(super) nix_settings: String,
    pub(super) nfu_build: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateCache {
    version: u32,
    pub(super) fingerprint: UpdateCacheFingerprint,
    pub(super) policy: EffectivePolicy,
    pub(super) packages: Vec<ManagedPackage>,
    pub(super) active_overrides: BTreeMap<String, OverrideEntry>,
    pub(super) planned_local_builds: Vec<String>,
    pub(super) notes: Vec<String>,
}

impl UpdateCache {
    pub(super) fn new(
        fingerprint: UpdateCacheFingerprint,
        policy: EffectivePolicy,
        packages: Vec<ManagedPackage>,
        active_overrides: BTreeMap<String, OverrideEntry>,
        planned_local_builds: Vec<String>,
        notes: Vec<String>,
    ) -> Option<Self> {
        if policy.has_sensitive_cache_urls() {
            return None;
        }
        Some(Self {
            version: UPDATE_CACHE_VERSION,
            fingerprint,
            policy,
            packages,
            active_overrides,
            planned_local_builds,
            notes,
        })
    }

    pub(super) fn parse(raw: &str) -> Option<Self> {
        let cache: Self = serde_json::from_str(raw).ok()?;
        if cache.version != UPDATE_CACHE_VERSION || cache.policy.has_sensitive_cache_urls() {
            return None;
        }
        let known_packages: HashSet<&str> =
            cache.packages.iter().map(|pkg| pkg.attr.as_str()).collect();
        if !cache
            .active_overrides
            .keys()
            .all(|attr| known_packages.contains(attr.as_str()))
        {
            return None;
        }
        if !cache
            .planned_local_builds
            .iter()
            .all(|attr| known_packages.contains(attr.as_str()))
        {
            return None;
        }
        let mut targets = BTreeMap::new();
        targets.insert(
            cache.fingerprint.target.clone(),
            cache.active_overrides.clone(),
        );
        NfuLock::new(1, BTreeMap::new(), targets)
            .ok()?
            .validate_paths(&cache.fingerprint.target)
            .ok()?;
        Some(cache)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PreparedUpdate {
    pub(super) flake_lock: String,
    pub(super) nfu_lock: String,
    pub(super) report: RunReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) update_cache: Option<UpdateCache>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SavedPreview {
    version: u32,
    pub(super) fingerprint: PreviewFingerprint,
    #[serde(flatten)]
    pub(super) candidate: PreparedUpdate,
}

impl SavedPreview {
    pub(super) fn new(fingerprint: PreviewFingerprint, mut candidate: PreparedUpdate) -> Self {
        if candidate
            .update_cache
            .as_ref()
            .is_some_and(|cache| cache.policy.has_sensitive_cache_urls())
        {
            candidate.update_cache = None;
        }
        Self {
            version: VERSION,
            fingerprint,
            candidate,
        }
    }

    pub(super) fn parse(raw: &str) -> Option<Self> {
        let mut preview: Self = serde_json::from_str(raw).ok()?;
        if preview
            .candidate
            .update_cache
            .as_ref()
            .is_some_and(|cache| cache.policy.has_sensitive_cache_urls())
        {
            preview.candidate.update_cache = None;
        }
        let candidate = &preview.candidate;
        if preview.version != VERSION
            || candidate.report.action != RunAction::Update
            || candidate.report.phase != RunPhase::Preview
            || candidate.report.target != preview.fingerprint.target
        {
            return None;
        }

        candidate
            .flake_lock
            .parse::<FlakeLock>()
            .ok()?
            .validate_graph()
            .ok()?;
        candidate
            .nfu_lock
            .parse::<NfuLock>()
            .ok()?
            .validate_paths(&preview.fingerprint.target)
            .ok()?;
        Some(preview)
    }
}
