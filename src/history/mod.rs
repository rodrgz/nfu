//! Approved-build ledger and its in-memory lookup index.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::lockfile::{LockedSource, OverrideEntry, OverrideSource};
use crate::shared::failure::FailureKind;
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

impl HistoryError {
    pub(crate) fn kind(&self) -> FailureKind {
        match self {
            Self::Fs(error) => error.kind(),
            Self::Json(_) | Self::Invalid(_) => FailureKind::Failure,
        }
    }
}

impl HistoryCommitError {
    pub(crate) fn kind(&self) -> FailureKind {
        match self {
            Self::Serialize(_) => FailureKind::Failure,
            Self::Write { write_error, .. } => write_error.kind(),
            Self::Sync(error) => error.kind(),
        }
    }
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

/// What a build validated besides its target and installable. Another target's
/// overrides are not part of it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BuildIdentity {
    #[serde(deserialize_with = "deserialize_blake3_digest")]
    flake_lock_blake3: String,
    #[serde(deserialize_with = "deserialize_blake3_digest")]
    overrides_blake3: String,
    #[serde(deserialize_with = "deserialize_blake3_digest")]
    source_blake3: String,
}

impl BuildIdentity {
    /// `overrides` are the target's own. `source_blake3` is the digest of the
    /// tracked files that were built.
    pub(crate) fn new(
        flake: &str,
        overrides: &BTreeMap<String, OverrideEntry>,
        source_blake3: String,
    ) -> Result<Self> {
        // Why a package was overridden does not change what is built.
        let sources: BTreeMap<&String, &OverrideSource> = overrides
            .iter()
            .map(|(package, entry)| (package, &entry.source))
            .collect();
        Ok(Self {
            flake_lock_blake3: blake3::hash(flake.as_bytes()).to_hex().to_string(),
            overrides_blake3: blake3::hash(&serde_json::to_vec(&sources)?)
                .to_hex()
                .to_string(),
            source_blake3,
        })
    }

    /// Whether both name the same pins and overrides, whatever the source.
    pub(crate) fn same_pair(&self, other: &Self) -> bool {
        self.flake_lock_blake3 == other.flake_lock_blake3
            && self.overrides_blake3 == other.overrides_blake3
    }
}

/// How the history knows an identity for a target and installable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Validation {
    Validated,
    /// The pins and overrides were validated with another source.
    SourceChanged,
    Unknown,
}

fn deserialize_blake3_digest<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    use serde::Deserialize as _;

    let digest = String::deserialize(deserializer)?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(serde::de::Error::custom(
            "lock digest must have 64 lowercase hexadecimal characters",
        ));
    }
    Ok(digest)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApprovedBuildRecord {
    #[serde(deserialize_with = "deserialize_schema_version")]
    pub(crate) schema_version: u32,
    pub(crate) validated_at: String,
    pub(crate) target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) installable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) identity: Option<BuildIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) commit: Option<String>,
    pub(crate) primary_input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) primary_locked: Option<LockedSource>,
    pub(crate) packages: std::collections::BTreeMap<String, PackageHistoryEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct LastKnownGood {
    pub(crate) locked: LockedSource,
}

fn deserialize_schema_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<u32, D::Error> {
    let version = <u32 as serde::Deserialize>::deserialize(deserializer)?;
    if version != 1 {
        return Err(serde::de::Error::custom(format!(
            "unsupported history schemaVersion {version}"
        )));
    }
    Ok(version)
}

impl ApprovedBuildRecord {
    /// Returns the last-known-good primary revision pin recorded for this package.
    pub(crate) fn approved_primary(&self, entry: &PackageHistoryEntry) -> Option<LastKnownGood> {
        let locked = match entry.source {
            PackageSource::Primary => self.primary_locked.as_ref()?,
            PackageSource::Release | PackageSource::LastKnownGood => entry.locked.as_ref()?,
            PackageSource::Input => return None,
        };
        Some(LastKnownGood {
            locked: locked.clone(),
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
    fn validation(
        &self,
        target: &str,
        installable: &str,
        identity: &BuildIdentity,
    ) -> Result<Validation>;
    fn fingerprint(&self) -> Result<Option<String>>;
}

/// Port used by the transaction core to read and append approved builds.
pub(crate) trait HistoryLedgerPort: HistoryReadPort {
    fn prepare_append(&mut self) -> Result<PreparedHistoryAppend>;
    fn commit_append(
        &mut self,
        prepared: PreparedHistoryAppend,
        record: &ApprovedBuildRecord,
    ) -> std::result::Result<(), HistoryCommitError>;
    #[cfg(test)]
    fn append(&mut self, record: &ApprovedBuildRecord) -> Result<()> {
        let prepared = self.prepare_append()?;
        self.commit_append(prepared, record).map_err(Into::into)
    }
}

mod jsonl_store;

pub(crate) use jsonl_store::{JsonlHistoryStore, PreparedHistoryAppend};
