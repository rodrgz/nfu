use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{NfuError, Result};
use crate::gitops::atomic_write_file;
use crate::lockfile::LockedSource;

fn default_schema_version() -> i64 {
    1
}

fn default_primary_input() -> String {
    "nixpkgs".to_string()
}

fn default_pkg_source() -> String {
    "primary".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageHistoryEntry {
    #[serde(default = "default_pkg_source")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedBuildRecord {
    #[serde(default = "default_schema_version")]
    pub schema_version: i64,
    #[serde(default)]
    pub validated_at: String,
    pub target: String,
    pub commit: String,
    #[serde(default = "default_primary_input")]
    pub primary_input: String,
    pub primary_locked: LockedSource,
    #[serde(default)]
    pub packages: BTreeMap<String, PackageHistoryEntry>,
}

#[derive(Debug, Clone)]
pub struct LastKnownGood {
    pub locked: LockedSource,
    pub approved_commit: String,
    pub validated_at: String,
}

pub struct HistoryStore {
    meta_dir: PathBuf,
}

impl HistoryStore {
    pub fn new(git_common_dir: &Path) -> Self {
        Self {
            meta_dir: git_common_dir.join("nfu"),
        }
    }

    pub fn history_path(&self) -> PathBuf {
        self.meta_dir.join("history.jsonl")
    }

    pub fn failure_log_path(&self) -> PathBuf {
        self.meta_dir.join("last-failure.log")
    }

    pub fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.meta_dir)
            .map_err(|e| NfuError::io("create metadata directory", &self.meta_dir, e))
    }

    pub fn append(&self, record: &ApprovedBuildRecord) -> Result<()> {
        self.ensure_dir()?;
        let path = self.history_path();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| NfuError::io("open", &path, e))?;
        let line = serde_json::to_string(record)?;
        writeln!(file, "{}", line).map_err(|e| NfuError::io("write", &path, e))?;
        file.sync_all().map_err(|e| NfuError::io("fsync", &path, e))?;
        Ok(())
    }

    pub fn load_all(&self) -> Result<Vec<ApprovedBuildRecord>> {
        let path = self.history_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&path).map_err(|e| NfuError::io("read", &path, e))?;
        let mut records = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let record: ApprovedBuildRecord = serde_json::from_str(trimmed).map_err(|e| {
                NfuError::History(format!(
                    "corrupt JSONL in '{}' line {}: {}",
                    path.display(),
                    idx + 1,
                    e
                ))
            })?;
            records.push(record);
        }
        Ok(records)
    }

    /// Finds the most recent approved build for `target` where `package` passed using
    /// the primary input (`source == "primary"`). A build where `package` passed via
    /// `stable` or `last-known-good` does NOT overwrite an older primary approval.
    pub fn last_working_primary(
        &self,
        target: &str,
        package: &str,
    ) -> Result<Option<LastKnownGood>> {
        let records = self.load_all()?;
        for rec in records.iter().rev() {
            if rec.target != target {
                continue;
            }
            if let Some(pkg) = rec.packages.get(package) {
                if pkg.source == "primary" {
                    return Ok(Some(LastKnownGood {
                        locked: rec.primary_locked.clone(),
                        approved_commit: rec.commit.clone(),
                        validated_at: rec.validated_at.clone(),
                    }));
                }
            }
        }
        Ok(None)
    }

    pub fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>> {
        let records = self.load_all()?;
        Ok(records.into_iter().rev().find(|r| r.target == target))
    }

    pub fn write_failure_log(&self, content: &str) -> Result<PathBuf> {
        self.ensure_dir()?;
        let path = self.failure_log_path();
        atomic_write_file(&path, content)?;
        Ok(path)
    }
}

/// Formats the current UTC timestamp in ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn now_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_unix_utc(secs)
}

pub fn format_unix_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

// Howard Hinnant's Euclidean civil-from-days algorithm (exact for all Gregorian dates).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_utc_timestamps() {
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_798_156_800), "2026-12-25T00:00:00Z");
    }
}
