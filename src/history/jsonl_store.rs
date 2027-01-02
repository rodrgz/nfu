use std::cell::{Ref, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::lockfile::LockedSource;
use crate::shared::fs_atomic::{FsError, file_hash};

use super::{
    ApprovedBuildRecord, BuildIdentity, HistoryError, HistoryLedgerPort, HistoryReadPort,
    PackageSource, Result, Validation,
};

/// Open, validated history handle ready to record an approval.
pub(crate) struct PreparedHistoryAppend {
    state: Option<PreparedFile>,
}

struct PreparedFile {
    file: File,
    path: PathBuf,
    pre_write_len: u64,
    needs_leading_newline: bool,
}

impl PreparedHistoryAppend {
    #[cfg(test)]
    pub(crate) fn noop() -> Self {
        Self { state: None }
    }
}

type PrimaryByInputPackage = HashMap<String, HashMap<String, LockedSource>>;
type ValidationsByInstallable = HashMap<String, HashSet<BuildIdentity>>;

/// How many line numbers the warning about skipped lines lists.
const LISTED_LINES: usize = 5;

/// Lines that could not be read. They stay in the file as they are.
struct SkippedLines {
    total: usize,
    first: Vec<usize>,
    reason: String,
}

impl SkippedLines {
    fn add(skipped: &mut Option<Self>, line: usize, reason: impl FnOnce() -> String) {
        let skipped = skipped.get_or_insert_with(|| Self {
            total: 0,
            first: Vec::new(),
            reason: reason(),
        });
        skipped.total += 1;
        if skipped.first.len() < LISTED_LINES {
            skipped.first.push(line);
        }
    }
}

fn parse_record(line: &[u8]) -> std::result::Result<ApprovedBuildRecord, String> {
    let record: ApprovedBuildRecord = serde_json::from_slice(line).map_err(|error| {
        // The position is within the line, which the warning already names.
        let message = error.to_string();
        message
            .split_once(" at line ")
            .map_or(message.as_str(), |(reason, _)| reason)
            .to_owned()
    })?;
    let pinless = record.packages.values().any(|entry| {
        entry.source != PackageSource::Input && record.approved_primary(entry).is_none()
    });
    if pinless {
        return Err("a package requires a 'locked' source pin".to_owned());
    }
    Ok(record)
}

#[derive(Default)]
struct HistoryIndex {
    skipped: Option<SkippedLines>,
    latest_by_target: HashMap<String, ApprovedBuildRecord>,
    primary_by_target: HashMap<String, PrimaryByInputPackage>,
    validations_by_target: HashMap<String, ValidationsByInstallable>,
}

impl HistoryIndex {
    fn insert(&mut self, record: ApprovedBuildRecord) {
        let primary = self
            .primary_by_target
            .entry(record.target.clone())
            .or_default()
            .entry(record.primary_input.clone())
            .or_default();
        for (package, entry) in &record.packages {
            if let Some(locked) = record.approved_primary(entry) {
                primary.insert(package.clone(), locked.clone());
            }
        }
        self.validations_by_target
            .entry(record.target.clone())
            .or_default()
            .entry(record.installable.clone())
            .or_default()
            .insert(record.identity.clone());
        self.latest_by_target.insert(record.target.clone(), record);
    }
}

/// JSONL-backed history with a single per-run index load.
pub(crate) struct JsonlHistoryStore {
    meta_dir: PathBuf,
    index: RefCell<Option<HistoryIndex>>,
}

impl JsonlHistoryStore {
    pub(crate) fn new(git_common_dir: &Path) -> Self {
        Self {
            meta_dir: git_common_dir.join("nfu"),
            index: RefCell::new(None),
        }
    }

    pub(crate) fn history_path(&self) -> PathBuf {
        self.meta_dir.join("history.jsonl")
    }

    pub(crate) fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.meta_dir)
            .map_err(|source| FsError::new("create metadata directory", &self.meta_dir, source))?;
        Ok(())
    }

    fn read_index(&self) -> Result<HistoryIndex> {
        let path = self.history_path();
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(HistoryIndex::default());
            }
            Err(source) => return Err(FsError::new("open", &path, source).into()),
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut line_no = 0usize;
        let mut index = HistoryIndex::default();
        loop {
            line.clear();
            let bytes = reader
                .read_until(b'\n', &mut line)
                .map_err(|source| FsError::new("read", &path, source))?;
            if bytes == 0 {
                break;
            }
            line_no += 1;
            let trimmed = line.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            match parse_record(trimmed) {
                Ok(record) => index.insert(record),
                Err(reason) => SkippedLines::add(&mut index.skipped, line_no, || reason),
            }
        }
        Ok(index)
    }

    /// What to tell the user about the lines this run could not read, if it
    /// read the history at all.
    pub(crate) fn warning(&self) -> Option<String> {
        let index = self.index.borrow();
        let skipped = index.as_ref()?.skipped.as_ref()?;
        let lines = skipped
            .first
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let more = match skipped.total - skipped.first.len() {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        Some(format!(
            "skipped {} unreadable line(s) of '{}' (line {lines}{more}); first: {}. \
             The file is left as it is, but last_known_good may miss a build. \
             Delete those lines to silence this warning.",
            skipped.total,
            self.history_path().display(),
            skipped.reason,
        ))
    }

    fn load_index(&self) -> Result<Ref<'_, HistoryIndex>> {
        if let Ok(index) = Ref::filter_map(self.index.borrow(), Option::as_ref) {
            return Ok(index);
        }
        let loaded = self.read_index()?;
        *self.index.borrow_mut() = Some(loaded);
        Ref::filter_map(self.index.borrow(), Option::as_ref)
            .map_err(|_| HistoryError::Invalid("history index unavailable".to_owned()))
    }
}

impl HistoryReadPort for JsonlHistoryStore {
    fn last_working_primary(
        &self,
        target: &str,
        primary: &str,
        package: &str,
    ) -> Result<Option<LockedSource>> {
        let index = self.load_index()?;
        Ok(index
            .primary_by_target
            .get(target)
            .and_then(|by_input| by_input.get(primary))
            .and_then(|packages| packages.get(package))
            .cloned())
    }

    fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>> {
        let index = self.load_index()?;
        Ok(index.latest_by_target.get(target).cloned())
    }

    fn targets(&self) -> Result<BTreeSet<String>> {
        let index = self.load_index()?;
        Ok(index.latest_by_target.keys().cloned().collect())
    }

    fn validation(
        &self,
        target: &str,
        installable: &str,
        identity: &BuildIdentity,
    ) -> Result<Validation> {
        let index = self.load_index()?;
        let Some(validated) = index
            .validations_by_target
            .get(target)
            .and_then(|target_receipts| target_receipts.get(installable))
        else {
            return Ok(Validation::Unknown);
        };
        Ok(if validated.contains(identity) {
            Validation::Validated
        } else if validated.iter().any(|other| other.same_pair(identity)) {
            Validation::SourceChanged
        } else {
            Validation::Unknown
        })
    }

    fn fingerprint(&self) -> Result<Option<String>> {
        Ok(file_hash(&self.history_path())?.map(|hash| hash.to_hex().to_string()))
    }
}

impl HistoryLedgerPort for JsonlHistoryStore {
    fn prepare_append(&mut self) -> Result<PreparedHistoryAppend> {
        // Reading first makes a build report the lines that it skips.
        drop(self.load_index()?);
        self.ensure_dir()?;
        let path = self.history_path();
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| FsError::new("open", &path, source))?;
        let pre_write_len = file
            .metadata()
            .map_err(|source| FsError::new("inspect", &path, source))?
            .len();
        let mut needs_leading_newline = false;

        if pre_write_len > 0 {
            file.seek(SeekFrom::Start(pre_write_len - 1))
                .map_err(|source| FsError::new("seek", &path, source))?;
            let mut tail = [0_u8; 1];
            file.read_exact(&mut tail)
                .map_err(|source| FsError::new("read", &path, source))?;
            // A truncated last line stays as it is; the record starts a new one.
            needs_leading_newline = tail[0] != b'\n';
            file.seek(SeekFrom::End(0))
                .map_err(|source| FsError::new("seek", &path, source))?;
        }

        Ok(PreparedHistoryAppend {
            state: Some(PreparedFile {
                file,
                path,
                pre_write_len,
                needs_leading_newline,
            }),
        })
    }

    fn commit_append(
        &mut self,
        prepared: PreparedHistoryAppend,
        record: &ApprovedBuildRecord,
    ) -> Result<()> {
        let Some(mut state) = prepared.state else {
            return Ok(());
        };
        let start = if state.needs_leading_newline {
            "\n"
        } else {
            ""
        };
        let line = format!("{start}{}\n", serde_json::to_string(record)?);
        let written = state
            .file
            .write_all(line.as_bytes())
            .and_then(|()| state.file.sync_all());
        written.map_err(|source| {
            // Best effort: a partial line would be skipped with a warning.
            let _ = state.file.set_len(state.pre_write_len);
            FsError::new("write history", &state.path, source)
        })?;
        // `prepare_append` filled the index, which later lookups use as it is.
        if let Some(index) = self.index.get_mut() {
            index.insert(record.clone());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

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

    impl JsonlHistoryStore {
        fn append(&mut self, record: &ApprovedBuildRecord) -> Result<()> {
            let prepared = self.prepare_append().unwrap();
            self.commit_append(prepared, record)
        }
    }

    fn record(source: PackageSource, package: &str) -> ApprovedBuildRecord {
        let mut packages = BTreeMap::new();
        packages.insert(
            package.to_string(),
            super::super::PackageHistoryEntry {
                source,
                version: "1".to_string(),
                input: "nixpkgs".to_string(),
                locked: None,
            },
        );
        ApprovedBuildRecord {
            schema_version: 1,
            validated_at: "2026-12-25T00:00:00Z".to_string(),
            target: "host".to_string(),
            installable: ".#host".to_string(),
            identity: BuildIdentity::new("", &BTreeMap::new(), "0".repeat(64)).unwrap(),
            primary_input: "nixpkgs".to_string(),
            primary_locked: Some(locked()),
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
            .as_mut()
            .unwrap()
            .fields
            .insert("rev".into(), "failed".into());
        release.packages.get_mut("qutebrowser").unwrap().locked = Some(locked());
        store.append(&release).unwrap();
        let mut reused = release.clone();
        reused.packages.get_mut("qutebrowser").unwrap().source = PackageSource::LastKnownGood;
        store.append(&reused).unwrap();
        let mut secondary = record(PackageSource::Input, "qutebrowser");
        secondary.packages.get_mut("qutebrowser").unwrap().input = "nixpkgs-stable".into();
        store.append(&secondary).unwrap();

        let store = JsonlHistoryStore::new(temp.path());
        let lkg = store
            .last_working_primary("host", "nixpkgs", "qutebrowser")
            .unwrap()
            .unwrap();
        assert_eq!(lkg, locked());
        assert!(
            store
                .last_working_primary("host", "other", "qutebrowser")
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
                .last_working_primary("host", "nixpkgs", "other")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn input_records_do_not_approve_the_primary() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = JsonlHistoryStore::new(temp.path());
        store
            .append(&record(PackageSource::Input, "fclones"))
            .unwrap();
        let store = JsonlHistoryStore::new(temp.path());
        assert!(store.latest_for_target("host").unwrap().is_some());
        assert!(
            store
                .last_working_primary("host", "nixpkgs", "fclones")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_receipt_without_an_identity_is_skipped_with_a_warning() {
        let temp = tempfile::tempdir().unwrap();
        let store = JsonlHistoryStore::new(temp.path());
        let mut line = serde_json::to_value(record(PackageSource::Primary, "hello")).unwrap();
        line.as_object_mut().unwrap().remove("identity");
        store.ensure_dir().unwrap();
        std::fs::write(store.history_path(), format!("{line}\n")).unwrap();

        assert!(
            store
                .last_working_primary("host", "nixpkgs", "hello")
                .unwrap()
                .is_none()
        );
        assert!(store.warning().unwrap().contains("identity"));
    }

    #[test]
    fn a_new_record_is_found_by_the_store_that_wrote_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut store = JsonlHistoryStore::new(temp.path());
        assert!(store.latest_for_target("host").unwrap().is_none());
        let written = record(PackageSource::Primary, "hello");
        store.append(&written).expect("append");
        assert!(store.latest_for_target("host").unwrap().is_some());
        assert_eq!(
            store
                .last_working_primary("host", "nixpkgs", "hello")
                .unwrap(),
            Some(locked())
        );
        assert_eq!(
            store
                .validation("host", ".#host", &written.identity)
                .unwrap(),
            Validation::Validated
        );
    }

    #[test]
    fn non_primary_record_does_not_replace_primary_lookup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut store = JsonlHistoryStore::new(temp.path());
        let primary = record(PackageSource::Primary, "hello");
        store.append(&primary).expect("append primary");
        let mut fallback = record(PackageSource::Input, "hello");
        fallback.validated_at = "later".to_string();
        store.append(&fallback).expect("append fallback");

        let store = JsonlHistoryStore::new(temp.path());
        let lkg = store
            .last_working_primary("host", "nixpkgs", "hello")
            .expect("indexed lookup")
            .expect("primary record");
        assert_eq!(lkg, locked());
        assert_eq!(
            store
                .latest_for_target("host")
                .expect("latest lookup")
                .expect("latest record")
                .validated_at,
            "later"
        );
    }

    #[test]
    fn serializes_typed_package_source_as_kebab_case() {
        let mut lkg_record = record(PackageSource::LastKnownGood, "hello");
        lkg_record.packages.get_mut("hello").unwrap().locked = Some(locked());
        let value = serde_json::to_value(lkg_record).expect("serialize history");
        assert_eq!(value["packages"]["hello"]["source"], "last-known-good");
        let parsed: ApprovedBuildRecord = serde_json::from_value(value).expect("parse history");
        assert_eq!(
            parsed.packages["hello"].source,
            PackageSource::LastKnownGood
        );
    }

    #[test]
    fn skips_unreadable_lines_and_reports_them_without_rewriting() {
        let valid_line =
            serde_json::to_string(&record(PackageSource::Primary, "hello")).expect("serialize");
        let mut unknown = record(PackageSource::Primary, "world");
        unknown.schema_version = 2;
        let mut content = format!("{}\n", serde_json::to_string(&unknown).unwrap()).into_bytes();
        content.extend_from_slice(b"{not-json\n\xff\xfe\n");
        content.extend_from_slice(b"{\"schemaVersion\":1,\"target\":\"host\"}\n");
        content.extend_from_slice(format!("\n{valid_line}\n").as_bytes());
        content.extend_from_slice("1\n2\n3\n".as_bytes());

        let temp = tempfile::tempdir().expect("tempdir");
        let store = JsonlHistoryStore::new(temp.path());
        store.ensure_dir().expect("ensure dir");
        fs::write(store.history_path(), &content).expect("write history");

        assert_eq!(store.warning(), None, "nothing was read yet");
        assert!(store.latest_for_target("host").unwrap().is_some());
        assert!(
            store
                .last_working_primary("host", "nixpkgs", "hello")
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .last_working_primary("host", "nixpkgs", "world")
                .unwrap()
                .is_none()
        );
        let warning = store.warning().expect("warning");
        for expected in [
            "skipped 7 unreadable line(s)",
            "history.jsonl",
            "(line 1, 2, 3, 4, 7 and 2 more)",
            "first: unsupported history schemaVersion 2.",
            "last_known_good may miss a build",
        ] {
            assert!(warning.contains(expected), "{expected}: {warning}");
        }
        assert_eq!(fs::read(store.history_path()).unwrap(), content);
    }

    #[test]
    fn prepare_and_commit_start_the_record_on_a_new_line() {
        let first = record(PackageSource::Primary, "hello");
        let second = record(PackageSource::Primary, "world");
        let first_json = serde_json::to_string(&first).unwrap();

        // 1. Empty 0-byte file -> appends 1 record ending with `\n`.
        let temp = tempfile::tempdir().unwrap();
        let mut store = JsonlHistoryStore::new(temp.path());
        store.ensure_dir().unwrap();
        fs::write(store.history_path(), b"").unwrap();
        let prep = store.prepare_append().unwrap();
        store.commit_append(prep, &first).unwrap();
        let content = fs::read_to_string(store.history_path()).unwrap();
        assert_eq!(content, format!("{first_json}\n"));

        // 2. `\n`-terminated file -> appends cleanly without extra blank lines.
        let prep = store.prepare_append().unwrap();
        store.commit_append(prep, &second).unwrap();
        let content = fs::read_to_string(store.history_path()).unwrap();
        assert_eq!(content.lines().count(), 2);

        // 3. Valid record missing trailing `\n` -> prepare succeeds, commit prepends `\n`, reload reads both.
        let temp_no_nl = tempfile::tempdir().unwrap();
        let mut store_no_nl = JsonlHistoryStore::new(temp_no_nl.path());
        store_no_nl.ensure_dir().unwrap();
        fs::write(store_no_nl.history_path(), &first_json).unwrap();
        let prep = store_no_nl.prepare_append().unwrap();
        store_no_nl.commit_append(prep, &second).unwrap();
        let repaired = fs::read_to_string(store_no_nl.history_path()).unwrap();
        assert_eq!(repaired.lines().count(), 2);
        assert!(repaired.ends_with('\n'));
        let reloaded = JsonlHistoryStore::new(temp_no_nl.path());
        assert!(
            reloaded
                .last_working_primary("host", "nixpkgs", "hello")
                .unwrap()
                .is_some()
        );
        assert!(
            reloaded
                .last_working_primary("host", "nixpkgs", "world")
                .unwrap()
                .is_some()
        );

        // 4. Truncated tail without `\n` -> kept; the record starts a new line.
        let temp_bad = tempfile::tempdir().unwrap();
        let mut store_bad = JsonlHistoryStore::new(temp_bad.path());
        store_bad.ensure_dir().unwrap();
        let truncated = r#"{"schemaVersion":1"#;
        fs::write(store_bad.history_path(), truncated).unwrap();
        let prep = store_bad.prepare_append().unwrap();
        store_bad.commit_append(prep, &first).unwrap();
        assert_eq!(
            fs::read_to_string(store_bad.history_path()).unwrap(),
            format!("{truncated}\n{first_json}\n")
        );
        let reloaded = JsonlHistoryStore::new(temp_bad.path());
        assert!(reloaded.latest_for_target("host").unwrap().is_some());
        assert!(reloaded.warning().unwrap().contains("(line 1)"));
    }

    #[test]
    fn a_failed_append_leaves_the_earlier_records_readable() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = JsonlHistoryStore::new(temp.path());
        store
            .append(&record(PackageSource::Primary, "hello"))
            .unwrap();

        // Nothing can be written through a file that was opened to be read.
        let mut prepared = store.prepare_append().unwrap();
        prepared.state.as_mut().unwrap().file = File::open(store.history_path()).unwrap();
        let error = store
            .commit_append(prepared, &record(PackageSource::Primary, "world"))
            .unwrap_err();
        assert!(error.to_string().contains("history.jsonl"), "{error}");

        let reloaded = JsonlHistoryStore::new(temp.path());
        assert!(
            reloaded
                .last_working_primary("host", "nixpkgs", "hello")
                .unwrap()
                .is_some()
        );
        assert!(reloaded.warning().is_none());
    }

    #[test]
    fn skips_pinless_release_and_lkg_entries_while_accepting_primary() {
        let zeros = "0".repeat(64);
        let identity = serde_json::json!({
            "flakeLockBlake3": zeros,
            "overridesBlake3": zeros,
            "sourceBlake3": zeros,
        });
        for source in ["last-known-good", "release"] {
            let temp = tempfile::tempdir().unwrap();
            let store = JsonlHistoryStore::new(temp.path());
            store.ensure_dir().unwrap();
            let line = serde_json::json!({
                "schemaVersion": 1,
                "validatedAt": "2026-12-25T00:00:00Z",
                "target": "host",
                "installable": ".#host",
                "identity": identity,
                "primaryInput": "nixpkgs",
                "primaryLocked": {
                    "type": "github",
                    "owner": "nixos",
                    "repo": "nixpkgs",
                    "rev": "abc123",
                    "narHash": "sha256-abc"
                },
                "packages": {
                    "hello": {
                        "source": source, "version": "", "input": "nixpkgs"
                    }
                }
            });
            fs::write(store.history_path(), format!("{line}\n")).unwrap();
            assert!(store.latest_for_target("host").unwrap().is_none());
            assert!(
                store
                    .last_working_primary("host", "nixpkgs", "hello")
                    .unwrap()
                    .is_none()
            );
            let warning = store.warning().expect("warning");
            assert!(
                warning.contains("requires a 'locked' source pin"),
                "{warning}"
            );
        }

        // Primary entry with `locked: null` is accepted and resolves via primary_locked.
        let temp = tempfile::tempdir().unwrap();
        let store = JsonlHistoryStore::new(temp.path());
        store.ensure_dir().unwrap();
        let primary_line = serde_json::json!({
            "schemaVersion": 1,
            "validatedAt": "2026-12-25T00:00:00Z",
            "target": "host",
            "installable": ".#host",
            "identity": identity,
            "primaryInput": "nixpkgs",
            "primaryLocked": {
                "type": "github",
                "owner": "nixos",
                "repo": "nixpkgs",
                "rev": "abc123",
                "narHash": "sha256-abc"
            },
            "packages": {
                "hello": {
                    "source": "primary",
                    "version": "",
                    "input": "nixpkgs",
                    "locked": null
                }
            }
        });
        fs::write(store.history_path(), format!("{primary_line}\n")).unwrap();
        let lkg = store
            .last_working_primary("host", "nixpkgs", "hello")
            .expect("primary history should load")
            .expect("primary entry resolves");
        assert_eq!(lkg, locked());
    }
}
