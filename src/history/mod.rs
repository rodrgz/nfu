//! Approved-build ledger and its in-memory lookup index.

use crate::lockfile::LockedSource;

#[derive(Debug, thiserror::Error)]
pub(crate) enum HistoryError {
    #[error(transparent)]
    Fs(#[from] crate::shared::fs_atomic::FsError),

    #[error("failed to parse or serialize JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub(crate) type Result<T> = std::result::Result<T, HistoryError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PackageSource {
    Primary,
    Release,
    Input,
    LastKnownGood,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PackageHistoryEntry {
    pub(crate) source: PackageSource,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) locked: Option<LockedSource>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApprovedBuildRecord {
    pub(crate) schema_version: u32,
    pub(crate) validated_at: String,
    pub(crate) target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) commit: Option<String>,
    pub(crate) primary_input: String,
    pub(crate) primary_locked: LockedSource,
    pub(crate) packages: std::collections::BTreeMap<String, PackageHistoryEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct LastKnownGood {
    pub(crate) locked: LockedSource,
    pub(crate) approved_commit: Option<String>,
}

impl ApprovedBuildRecord {
    /// Older last-known-good records lack a full pin. Never substitute
    /// the global candidate revision for a missing package pin.
    pub(crate) fn approved_primary(&self, entry: &PackageHistoryEntry) -> Option<LastKnownGood> {
        let locked = match entry.source {
            PackageSource::Primary => &self.primary_locked,
            PackageSource::Release | PackageSource::LastKnownGood => entry.locked.as_ref()?,
            PackageSource::Input => return None,
        };
        Some(LastKnownGood {
            locked: locked.clone(),
            approved_commit: self
                .commit
                .as_deref()
                .filter(|sha| !sha.is_empty())
                .map(str::to_owned),
        })
    }
}

/// Read-only port used by resolution and baseline overlays to inspect approved builds.
pub(crate) trait HistoryReadPort {
    fn last_working_primary(
        &self,
        target: &str,
        primary: &str,
        package: &str,
    ) -> Result<Option<LastKnownGood>>;
    fn primary_history_diagnostic(&self, _target: &str, primary: &str, _package: &str) -> String {
        format!("no package history available for primary '{primary}'")
    }
    fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>>;
}

/// Port used by the transaction core to read and append approved builds.
pub(crate) trait HistoryLedgerPort: HistoryReadPort {
    fn append(&mut self, record: &ApprovedBuildRecord) -> Result<()>;
}

mod jsonl_store;

pub(crate) use jsonl_store::JsonlHistoryStore;
