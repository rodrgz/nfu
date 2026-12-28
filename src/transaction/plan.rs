use serde::{Deserialize, Serialize};

use crate::lockfile::{FlakeLock, NfuLock};

use super::{RunAction, RunPhase, RunReport};

const VERSION: u32 = 1;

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

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PreparedUpdate {
    pub(super) flake_lock: String,
    pub(super) nfu_lock: String,
    pub(super) report: RunReport,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SavedPreview {
    version: u32,
    pub(super) fingerprint: PreviewFingerprint,
    #[serde(flatten)]
    pub(super) candidate: PreparedUpdate,
}

impl SavedPreview {
    pub(super) fn new(fingerprint: PreviewFingerprint, candidate: PreparedUpdate) -> Self {
        Self {
            version: VERSION,
            fingerprint,
            candidate,
        }
    }

    pub(super) fn parse(raw: &str) -> Option<Self> {
        let preview: Self = serde_json::from_str(raw).ok()?;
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
