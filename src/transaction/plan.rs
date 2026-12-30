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
    /// The target asked for, or all of them.
    pub(super) target: Option<String>,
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

    /// The saved checks of each target, without those that can't be trusted.
    pub(super) fn parse_all(raw: &str) -> BTreeMap<String, Self> {
        let mut caches: BTreeMap<String, Self> = serde_json::from_str(raw).unwrap_or_default();
        caches.retain(|target, cache| *target == cache.fingerprint.target && cache.is_usable());
        caches
    }

    fn is_usable(&self) -> bool {
        if self.version != UPDATE_CACHE_VERSION || self.policy.has_sensitive_cache_urls() {
            return false;
        }
        let known_packages: HashSet<&str> =
            self.packages.iter().map(|pkg| pkg.attr.as_str()).collect();
        let known = |attr: &String| known_packages.contains(attr.as_str());
        if !self.active_overrides.keys().all(known) || !self.planned_local_builds.iter().all(known)
        {
            return false;
        }
        let targets = BTreeMap::from([(
            self.fingerprint.target.clone(),
            self.active_overrides.clone(),
        )]);
        NfuLock::new(1, targets)
            .is_ok_and(|lock| lock.validate_paths(&self.fingerprint.target).is_ok())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PreparedUpdate {
    pub(super) flake_lock: String,
    pub(super) nfu_lock: String,
    pub(super) report: RunReport,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) update_caches: BTreeMap<String, UpdateCache>,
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
        candidate
            .update_caches
            .retain(|_, cache| !cache.policy.has_sensitive_cache_urls());
        Self {
            version: VERSION,
            fingerprint,
            candidate,
        }
    }

    pub(super) fn parse(raw: &str) -> Option<Self> {
        let mut preview: Self = serde_json::from_str(raw).ok()?;
        preview
            .candidate
            .update_caches
            .retain(|_, cache| !cache.policy.has_sensitive_cache_urls());
        let candidate = &preview.candidate;
        if preview.version != VERSION
            || candidate.report.action != RunAction::Update
            || candidate.report.phase != RunPhase::Preview
            || candidate.report.targets.is_empty()
            || preview
                .fingerprint
                .target
                .as_ref()
                .is_some_and(|target| !candidate.report.targets.keys().eq([target]))
        {
            return None;
        }

        candidate
            .flake_lock
            .parse::<FlakeLock>()
            .ok()?
            .validate_graph()
            .ok()?;
        let nfu_lock = candidate.nfu_lock.parse::<NfuLock>().ok()?;
        for target in candidate.report.targets.keys() {
            nfu_lock.validate_paths(target).ok()?;
        }
        Some(preview)
    }
}
