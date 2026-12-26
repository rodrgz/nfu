use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::shared::fs_atomic::FsError;

use super::{
    ApprovedBuildRecord, HistoryError, HistoryLedgerPort, HistoryReadPort, LastKnownGood,
    PackageSource, Result,
};

#[derive(Default)]
struct HistoryIndex {
    latest_by_target: HashMap<String, ApprovedBuildRecord>,
    inputs_by_target_package: HashMap<(String, String), BTreeMap<String, usize>>,
    primary_by_target_input_package: HashMap<(String, String), HashMap<String, LastKnownGood>>,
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
        for (package, entry) in &record.packages {
            let input = entry.input.as_deref().unwrap_or(&record.primary_input);
            *self
                .inputs_by_target_package
                .entry((record.target.clone(), package.clone()))
                .or_default()
                .entry(input.to_owned())
                .or_default() += 1;
            if let Some(approved) = record.approved_primary(entry) {
                let packages = self
                    .primary_by_target_input_package
                    .entry((record.target.clone(), record.primary_input.clone()))
                    .or_default();
                // Keep approvedCommit stable when an unchanged override is validated
                // again. Otherwise every retry would rewrite the lock and commit it.
                if entry.source == PackageSource::LastKnownGood
                    && packages
                        .get(package)
                        .is_some_and(|previous| previous.locked == approved.locked)
                {
                    continue;
                }
                packages.insert(package.clone(), approved);
            }
        }
        self.latest_by_target.insert(record.target.clone(), record);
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
        fs::create_dir_all(&self.meta_dir)
            .map_err(|source| FsError::new("create metadata directory", &self.meta_dir, source))?;
        Ok(())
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
        let raw =
            fs::read_to_string(&path).map_err(|source| FsError::new("read", &path, source))?;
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

impl HistoryReadPort for JsonlHistoryStore {
    fn last_working_primary(
        &self,
        target: &str,
        primary: &str,
        package: &str,
    ) -> Result<Option<LastKnownGood>> {
        self.ensure_loaded()?;
        Ok(self
            .index
            .borrow()
            .as_ref()
            .expect("history index loaded")
            .primary_by_target_input_package
            .get(&(target.to_owned(), primary.to_owned()))
            .and_then(|packages| packages.get(package))
            .cloned())
    }

    fn primary_history_diagnostic(&self, target: &str, primary: &str, package: &str) -> String {
        // Called after last_working_primary has loaded the index.
        let index = self.index.borrow();
        let counts = index.as_ref().and_then(|idx| {
            idx.inputs_by_target_package
                .get(&(target.to_owned(), package.to_owned()))
        });
        let mut total = 0;
        let mut sources = Vec::new();
        for (input, count) in counts.into_iter().flatten() {
            total += count;
            sources.push(format!("{input}: {count}"));
        }
        format!(
            "[{target}/{package}] {total} history record(s) [{}], no validated revision for primary '{primary}'",
            sources.join(", ")
        )
    }

    fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>> {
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
}

impl HistoryLedgerPort for JsonlHistoryStore {
    /// Append a record and update an already-loaded index in place.
    fn append(&mut self, record: &ApprovedBuildRecord) -> Result<()> {
        self.ensure_dir()?;
        let path = self.history_path();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|source| FsError::new("open", &path, source))?;
        let line = serde_json::to_string(record)?;
        writeln!(file, "{}", line).map_err(|source| FsError::new("write", &path, source))?;
        file.sync_all()
            .map_err(|source| FsError::new("fsync", &path, source))?;

        if let Some(index) = self.index.get_mut().as_mut() {
            index.insert(record.clone());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
                locked: None,
            },
        );
        ApprovedBuildRecord {
            schema_version: 1,
            validated_at: "2026-12-25T00:00:00Z".to_string(),
            target: "lambda".to_string(),
            commit: Some("deadbeef".to_string()),
            primary_input: "nixpkgs".to_string(),
            primary_locked: locked(),
            packages,
        }
    }

    #[test]
    fn release_is_approved_independently_of_global_revision_and_secondary() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = JsonlHistoryStore::new(temp.path());
        let mut release = record(PackageSource::Release, "qutebrowser");
        release
            .primary_locked
            .fields
            .insert("rev".into(), "failed".into());
        release.packages.get_mut("qutebrowser").unwrap().locked = Some(locked());
        store.append(&release).unwrap();
        let mut reused = release.clone();
        reused.commit = Some("reused".into());
        reused.packages.get_mut("qutebrowser").unwrap().source = PackageSource::LastKnownGood;
        store.append(&reused).unwrap();
        let mut secondary = record(PackageSource::Input, "qutebrowser");
        secondary.commit = Some("later".into());
        secondary.packages.get_mut("qutebrowser").unwrap().input = Some("nixpkgs-stable".into());
        store.append(&secondary).unwrap();

        let store = JsonlHistoryStore::new(temp.path());
        let lkg = store
            .last_working_primary("lambda", "nixpkgs", "qutebrowser")
            .unwrap()
            .unwrap();
        assert_eq!(lkg.locked, locked());
        assert_eq!(lkg.approved_commit, release.commit);
        assert!(
            store
                .last_working_primary("lambda", "other", "qutebrowser")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .last_working_primary("server", "nixpkgs", "qutebrowser")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .last_working_primary("lambda", "nixpkgs", "other")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn counts_input_records_without_approving_the_primary() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = JsonlHistoryStore::new(temp.path());
        let mut secondary = record(PackageSource::Input, "fclones");
        secondary.packages.get_mut("fclones").unwrap().input = Some("nixpkgs-stable".into());
        for _ in 0..15 {
            store.append(&secondary).unwrap();
        }
        assert!(
            store
                .last_working_primary("lambda", "nixpkgs", "fclones")
                .unwrap()
                .is_none()
        );
        let message = store.primary_history_diagnostic("lambda", "nixpkgs", "fclones");
        assert!(
            message.contains("15 history record(s) [nixpkgs-stable: 15]"),
            "{message}"
        );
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
                .last_working_primary("lambda", "nixpkgs", "hello")
                .expect("indexed lookup")
                .is_some()
        );
        assert!(
            store
                .last_working_primary("lambda", "release", "hello")
                .expect("different primary input")
                .is_none()
        );
    }

    #[test]
    fn non_primary_record_does_not_replace_primary_lookup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut store = JsonlHistoryStore::new(temp.path());
        let mut primary = record(PackageSource::Primary, "hello");
        primary.commit = Some("primary-commit".to_string());
        store.append(&primary).expect("append primary");
        let mut fallback = record(PackageSource::Input, "hello");
        fallback.commit = Some("fallback-commit".to_string());
        store.append(&fallback).expect("append fallback");

        let lkg = store
            .last_working_primary("lambda", "nixpkgs", "hello")
            .expect("indexed lookup")
            .expect("primary record");
        assert_eq!(lkg.approved_commit.as_deref(), Some("primary-commit"));
        assert_eq!(
            store
                .latest_for_target("lambda")
                .expect("latest lookup")
                .expect("latest record")
                .commit
                .as_deref(),
            Some("fallback-commit")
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

    #[test]
    fn commitless_and_legacy_records_resolve_last_working_primary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut store = JsonlHistoryStore::new(temp.path());
        let mut commitless = record(PackageSource::Primary, "hello");
        commitless.commit = None;
        let serialized = serde_json::to_string(&commitless).expect("serialize");
        assert!(!serialized.contains("\"commit\""));
        store.append(&commitless).expect("append commitless");

        let reloaded = JsonlHistoryStore::new(temp.path());
        let lkg = reloaded
            .last_working_primary("lambda", "nixpkgs", "hello")
            .expect("lookup")
            .expect("entry");
        assert_eq!(lkg.locked, locked());
        assert_eq!(lkg.approved_commit, None);
    }

    #[test]
    fn rejects_corrupt_or_incomplete_jsonl_line() {
        let valid_line =
            serde_json::to_string(&record(PackageSource::Primary, "hello")).expect("serialize");

        for (content, expected_line) in [
            (format!("{valid_line}\n{{not-json\n"), "line 2"),
            (
                r#"{"schemaVersion":1,"target":"lambda"}"#.to_string(),
                "line 1",
            ),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let store = JsonlHistoryStore::new(temp.path());
            store.ensure_dir().expect("ensure dir");
            fs::write(store.history_path(), content).expect("write corrupt history");

            let error = store
                .latest_for_target("lambda")
                .expect_err("corrupt or incomplete JSONL must fail");
            assert!(
                matches!(
                    &error,
                    HistoryError::Invalid(msg)
                        if msg.contains("corrupt JSONL") && msg.contains(expected_line)
                ),
                "unexpected error: {error:?}"
            );
        }
    }
}
