//! Approved-build ledger and its in-memory lookup index.

use std::path::PathBuf;

use crate::lockfile::LockedSource;
use crate::shared::fs_atomic::FsError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum HistoryError {
    #[error(transparent)]
    Fs(#[from] FsError),

    #[error("failed to parse or serialize JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HistoryCommitError {
    #[error("failed to serialize history record: {0}")]
    Serialize(#[from] serde_json::Error),

    #[error(
        "failed to write history '{path}': {write_error}{}",
        rollback_suffix(.rollback_error.as_ref())
    )]
    Write {
        path: PathBuf,
        #[source]
        write_error: FsError,
        rollback_error: Option<FsError>,
    },

    #[error(transparent)]
    Sync(FsError),
}

fn rollback_suffix(err: Option<&FsError>) -> String {
    match err {
        Some(err) => format!("; rollback to pre-write length also failed: {err}"),
        None => String::new(),
    }
}

impl From<HistoryCommitError> for HistoryError {
    fn from(err: HistoryCommitError) -> Self {
        match err {
            HistoryCommitError::Serialize(e) => Self::Json(e),
            HistoryCommitError::Write {
                rollback_error: None,
                write_error,
                ..
            } => Self::Fs(write_error),
            HistoryCommitError::Write { .. } => Self::Invalid(err.to_string()),
            HistoryCommitError::Sync(e) => Self::Fs(e),
        }
    }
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
#[serde(try_from = "RawPackageHistoryEntry", rename_all = "camelCase")]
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

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPackageHistoryEntry {
    source: PackageSource,
    #[serde(default)]
    version: String,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    rev: Option<String>,
    #[serde(default)]
    locked: Option<LockedSource>,
}

impl TryFrom<RawPackageHistoryEntry> for PackageHistoryEntry {
    type Error = HistoryError;

    fn try_from(raw: RawPackageHistoryEntry) -> Result<Self> {
        if matches!(
            raw.source,
            PackageSource::Release | PackageSource::LastKnownGood
        ) && raw.locked.is_none()
        {
            return Err(HistoryError::Invalid(format!(
                "history entry with source '{}' requires a 'locked' source pin",
                match raw.source {
                    PackageSource::Release => "release",
                    PackageSource::LastKnownGood => "last-known-good",
                    PackageSource::Primary | PackageSource::Input => unreachable!(),
                }
            )));
        }
        Ok(Self {
            source: raw.source,
            version: raw.version,
            input: raw.input,
            rev: raw.rev,
            locked: raw.locked,
        })
    }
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
    /// Returns the last-known-good primary revision pin recorded for this package.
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
    fn prepare_append(&mut self) -> Result<PreparedHistoryAppend>;
    fn commit_append(
        &mut self,
        prepared: PreparedHistoryAppend,
        record: &ApprovedBuildRecord,
    ) -> std::result::Result<(), HistoryCommitError>;
    fn append(&mut self, record: &ApprovedBuildRecord) -> Result<()> {
        let prepared = self.prepare_append()?;
        self.commit_append(prepared, record).map_err(Into::into)
    }
}

mod jsonl_store;

pub(crate) use jsonl_store::{JsonlHistoryStore, PreparedHistoryAppend};
