use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::{
    ApprovedBuildRecord, HistoryError, HistoryLedgerPort, LastKnownGood, PackageSource, Result,
};

#[derive(Default)]
struct HistoryIndex {
    latest_by_target: HashMap<String, ApprovedBuildRecord>,
    primary_by_target_package: HashMap<String, HashMap<String, LastKnownGood>>,
}

impl HistoryIndex {
    fn from_records(records: Vec<ApprovedBuildRecord>) -> Self {
        let mut index = Self::default();
        for record in records {
            index.insert(record);
        }
        index
    }

    fn insert(&mut self, record: ApprovedBuildRecord) {
        self.latest_by_target
            .insert(record.target.clone(), record.clone());
        for (package, entry) in &record.packages {
            if entry.source == PackageSource::Primary {
                self.primary_by_target_package
                    .entry(record.target.clone())
                    .or_default()
                    .insert(
                        package.clone(),
                        LastKnownGood {
                            locked: record.primary_locked.clone(),
                            approved_commit: record.commit.clone(),
                        },
                    );
            }
        }
    }
}

/// JSONL-backed history with a single per-run index load.
pub struct JsonlHistoryStore {
    meta_dir: PathBuf,
    index: RefCell<Option<HistoryIndex>>,
}

impl JsonlHistoryStore {
    pub fn new(git_common_dir: &Path) -> Self {
        Self {
            meta_dir: git_common_dir.join("nfu"),
            index: RefCell::new(None),
        }
    }

    pub fn history_path(&self) -> PathBuf {
        self.meta_dir.join("history.jsonl")
    }

    pub fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.meta_dir).map_err(|source| HistoryError::Io {
            action: "create metadata directory",
            path: self.meta_dir.clone(),
            source,
        })
    }

    /// Append a record and update an already-loaded index in place.
    pub fn append(&mut self, record: &ApprovedBuildRecord) -> Result<()> {
        self.ensure_dir()?;
        let path = self.history_path();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|source| HistoryError::Io {
                action: "open",
                path: path.clone(),
                source,
            })?;
        let line = serde_json::to_string(record)?;
        writeln!(file, "{}", line).map_err(|source| HistoryError::Io {
            action: "write",
            path: path.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| HistoryError::Io {
            action: "fsync",
            path: path.clone(),
            source,
        })?;

        if let Some(index) = self.index.get_mut().as_mut() {
            index.insert(record.clone());
        }
        Ok(())
    }

    pub fn last_working_primary(
        &self,
        target: &str,
        package: &str,
    ) -> Result<Option<LastKnownGood>> {
        self.ensure_loaded()?;
        Ok(self
            .index
            .borrow()
            .as_ref()
            .expect("history index loaded")
            .primary_by_target_package
            .get(target)
            .and_then(|packages| packages.get(package))
            .cloned())
    }

    pub fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>> {
        self.ensure_loaded()?;
        Ok(self
            .index
            .borrow()
            .as_ref()
            .expect("history index loaded")
            .latest_by_target
            .get(target)
            .cloned())
    }

    fn ensure_loaded(&self) -> Result<()> {
        if self.index.borrow().is_some() {
            return Ok(());
        }
        let path = self.history_path();
        if !path.exists() {
            *self.index.borrow_mut() = Some(HistoryIndex::default());
            return Ok(());
        }
        let raw = fs::read_to_string(&path).map_err(|source| HistoryError::Io {
            action: "read",
            path: path.clone(),
            source,
        })?;
        let mut records = Vec::new();
        for (index, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let record: ApprovedBuildRecord = serde_json::from_str(trimmed).map_err(|source| {
                HistoryError::Invalid(format!(
                    "corrupt JSONL in '{}' line {}: {}",
                    path.display(),
                    index + 1,
                    source
                ))
            })?;
            records.push(record);
        }
        *self.index.borrow_mut() = Some(HistoryIndex::from_records(records));
        Ok(())
    }
}

impl HistoryLedgerPort for JsonlHistoryStore {
    fn append(&mut self, record: &ApprovedBuildRecord) -> Result<()> {
        self.append(record)
    }

    fn last_working_primary(&self, target: &str, package: &str) -> Result<Option<LastKnownGood>> {
        JsonlHistoryStore::last_working_primary(self, target, package)
    }

    fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>> {
        JsonlHistoryStore::latest_for_target(self, target)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::lockfile::LockedSource;

    fn locked() -> LockedSource {
        serde_json::from_value(serde_json::json!({
            "type": "github",
            "owner": "nixos",
            "repo": "nixpkgs",
            "rev": "abc123",
            "narHash": "sha256-abc"
        }))
        .expect("valid locked source")
    }

    fn record(source: PackageSource, package: &str) -> ApprovedBuildRecord {
        let mut packages = BTreeMap::new();
        packages.insert(
            package.to_string(),
            super::super::PackageHistoryEntry {
                source,
                version: "1".to_string(),
                input: None,
                rev: None,
            },
        );
        ApprovedBuildRecord {
            schema_version: 1,
            validated_at: "2026-12-25T00:00:00Z".to_string(),
            target: "lambda".to_string(),
            commit: "deadbeef".to_string(),
            primary_input: "nixpkgs".to_string(),
            primary_locked: locked(),
            packages,
        }
    }

    #[test]
    fn indexes_jsonl_once_and_updates_after_append() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut store = JsonlHistoryStore::new(temp.path());
        assert!(
            store
                .latest_for_target("lambda")
                .expect("empty history")
                .is_none()
        );
        store
            .append(&record(PackageSource::Primary, "hello"))
            .expect("append");
        assert!(
            store
                .last_working_primary("lambda", "hello")
                .expect("indexed lookup")
                .is_some()
        );
    }

    #[test]
    fn non_primary_record_does_not_replace_primary_lookup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut store = JsonlHistoryStore::new(temp.path());
        let mut primary = record(PackageSource::Primary, "hello");
        primary.commit = "primary-commit".to_string();
        store.append(&primary).expect("append primary");
        let mut fallback = record(PackageSource::Input, "hello");
        fallback.commit = "fallback-commit".to_string();
        store.append(&fallback).expect("append fallback");

        let lkg = store
            .last_working_primary("lambda", "hello")
            .expect("indexed lookup")
            .expect("primary record");
        assert_eq!(lkg.approved_commit, "primary-commit");
        assert_eq!(
            store
                .latest_for_target("lambda")
                .expect("latest lookup")
                .expect("latest record")
                .commit,
            "fallback-commit"
        );
    }

    #[test]
    fn serializes_typed_package_source_as_kebab_case() {
        let value = serde_json::to_value(record(PackageSource::LastKnownGood, "hello"))
            .expect("serialize history");
        assert_eq!(value["packages"]["hello"]["source"], "last-known-good");
        let parsed: ApprovedBuildRecord = serde_json::from_value(value).expect("parse history");
        assert_eq!(
            parsed.packages["hello"].source,
            PackageSource::LastKnownGood
        );
    }
}
