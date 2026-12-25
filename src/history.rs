use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::json::{self, JsonValue};
use crate::lockfile::LockedSource;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageHistoryEntry {
    pub source: String,
    pub version: String,
    pub input: Option<String>,
    pub rev: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ApprovedBuildRecord {
    pub schema_version: i64,
    pub validated_at: String,
    pub target: String,
    pub commit: String,
    pub primary_input: String,
    pub primary_locked: LockedSource,
    pub packages: BTreeMap<String, PackageHistoryEntry>,
}

impl ApprovedBuildRecord {
    pub fn to_json(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert(
            "schemaVersion".to_string(),
            JsonValue::Int(self.schema_version),
        );
        root.insert(
            "validatedAt".to_string(),
            JsonValue::String(self.validated_at.clone()),
        );
        root.insert("target".to_string(), JsonValue::String(self.target.clone()));
        root.insert("commit".to_string(), JsonValue::String(self.commit.clone()));
        root.insert(
            "primaryInput".to_string(),
            JsonValue::String(self.primary_input.clone()),
        );
        root.insert("primaryLocked".to_string(), self.primary_locked.to_json());

        let mut pkgs = BTreeMap::new();
        for (name, entry) in &self.packages {
            let mut po = BTreeMap::new();
            po.insert("source".to_string(), JsonValue::String(entry.source.clone()));
            if !entry.version.is_empty() {
                po.insert(
                    "version".to_string(),
                    JsonValue::String(entry.version.clone()),
                );
            }
            if let Some(inp) = &entry.input {
                po.insert("input".to_string(), JsonValue::String(inp.clone()));
            }
            if let Some(rev) = &entry.rev {
                po.insert("rev".to_string(), JsonValue::String(rev.clone()));
            }
            pkgs.insert(name.clone(), JsonValue::Object(po));
        }
        root.insert("packages".to_string(), JsonValue::Object(pkgs));
        JsonValue::Object(root)
    }

    pub fn from_json(val: &JsonValue) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "history record must be an object".to_string())?;
        let schema_version = obj
            .get("schemaVersion")
            .and_then(|v| v.as_i64())
            .unwrap_or(1);
        let validated_at = obj
            .get("validatedAt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let target = obj
            .get("target")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "history record missing 'target'".to_string())?
            .to_string();
        let commit = obj
            .get("commit")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "history record missing 'commit'".to_string())?
            .to_string();
        let primary_input = obj
            .get("primaryInput")
            .and_then(|v| v.as_str())
            .unwrap_or("nixpkgs")
            .to_string();
        let locked_val = obj
            .get("primaryLocked")
            .ok_or_else(|| "history record missing 'primaryLocked'".to_string())?;
        let primary_locked = LockedSource::from_json(locked_val)?;

        let mut packages = BTreeMap::new();
        if let Some(pkgs_obj) = obj.get("packages").and_then(|v| v.as_object()) {
            for (pkg, pval) in pkgs_obj {
                if let Some(po) = pval.as_object() {
                    let source = po
                        .get("source")
                        .and_then(|v| v.as_str())
                        .unwrap_or("primary")
                        .to_string();
                    let version = po
                        .get("version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let input = po
                        .get("input")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let rev = po
                        .get("rev")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    packages.insert(
                        pkg.clone(),
                        PackageHistoryEntry {
                            source,
                            version,
                            input,
                            rev,
                        },
                    );
                }
            }
        }

        Ok(Self {
            schema_version,
            validated_at,
            target,
            commit,
            primary_input,
            primary_locked,
            packages,
        })
    }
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

    pub fn ensure_dir(&self) -> Result<(), String> {
        fs::create_dir_all(&self.meta_dir).map_err(|e| {
            format!(
                "failed to create metadata directory '{}': {}",
                self.meta_dir.display(),
                e
            )
        })
    }

    pub fn append(&self, record: &ApprovedBuildRecord) -> Result<(), String> {
        self.ensure_dir()?;
        let path = self.history_path();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("failed to open '{}': {}", path.display(), e))?;
        let line = record.to_json().to_compact_string();
        writeln!(file, "{}", line)
            .map_err(|e| format!("failed to write '{}': {}", path.display(), e))?;
        file.sync_all()
            .map_err(|e| format!("failed to fsync '{}': {}", path.display(), e))?;
        Ok(())
    }

    pub fn load_all(&self) -> Result<Vec<ApprovedBuildRecord>, String> {
        let path = self.history_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read '{}': {}", path.display(), e))?;
        let mut records = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val = json::parse(trimmed).map_err(|e| {
                format!(
                    "corrupt JSONL in '{}' line {}: {}",
                    path.display(),
                    idx + 1,
                    e
                )
            })?;
            records.push(ApprovedBuildRecord::from_json(&val)?);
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
    ) -> Result<Option<LastKnownGood>, String> {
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

    pub fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>, String> {
        let records = self.load_all()?;
        Ok(records.into_iter().rev().find(|r| r.target == target))
    }

    pub fn write_failure_log(&self, content: &str) -> Result<PathBuf, String> {
        self.ensure_dir()?;
        let path = self.failure_log_path();
        let tmp = self.meta_dir.join(format!("last-failure.log.tmp.{}", std::process::id()));
        fs::write(&tmp, content)
            .map_err(|e| format!("failed to write diagnostic log '{}': {}", tmp.display(), e))?;
        fs::rename(&tmp, &path)
            .map_err(|e| format!("failed to finalize diagnostic log '{}': {}", path.display(), e))?;
        Ok(path)
    }
}

/// Formats the current UTC timestamp in ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`) without external crates.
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
