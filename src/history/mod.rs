//! Approved-build ledger and its in-memory lookup index.

use std::path::PathBuf;

use crate::lockfile::LockedSource;

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("failed to {action} '{path}': {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON parse/serialize error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, HistoryError>;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PackageSource {
    Primary,
    Input,
    LastKnownGood,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageHistoryEntry {
    pub source: PackageSource,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedBuildRecord {
    pub schema_version: i64,
    pub validated_at: String,
    pub target: String,
    pub commit: String,
    pub primary_input: String,
    pub primary_locked: LockedSource,
    pub packages: std::collections::BTreeMap<String, PackageHistoryEntry>,
}

#[derive(Debug, Clone)]
pub struct LastKnownGood {
    pub locked: LockedSource,
    pub approved_commit: String,
}

/// Port used by the transaction core to read and append approved builds.
pub trait HistoryLedgerPort {
    fn append(&mut self, record: &ApprovedBuildRecord) -> Result<()>;
    fn last_working_primary(&self, target: &str, package: &str) -> Result<Option<LastKnownGood>>;
    fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>>;
}

mod jsonl_store;

pub use jsonl_store::JsonlHistoryStore;
