use std::cell::{Ref, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::shared::fs_atomic::{FsError, file_hash};

use super::{
    ApprovedBuildRecord, BuildIdentity, HistoryCommitError, HistoryError, HistoryLedgerPort,
    HistoryReadPort, LastKnownGood, Result, Validation,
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
    created_new: bool,
}

impl PreparedHistoryAppend {
    #[cfg(test)]
    pub(crate) fn noop() -> Self {
        Self { state: None }
    }
}

impl Drop for PreparedFile {
    fn drop(&mut self) {
        if self.created_new {
            let _ = fs::remove_file(&self.path);
        }
    }
}

type InputCountsByPackage = HashMap<String, BTreeMap<String, usize>>;
type PrimaryByInputPackage = HashMap<String, HashMap<String, LastKnownGood>>;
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
    if record.primary_locked.is_none() && !record.packages.is_empty() {
        return Err("package history requires primaryLocked".to_owned());
    }
    Ok(record)
}

#[derive(Default)]
struct HistoryIndex {
    skipped: Option<SkippedLines>,
    latest_by_target: HashMap<String, ApprovedBuildRecord>,
    inputs_by_target: HashMap<String, InputCountsByPackage>,
    primary_by_target: HashMap<String, PrimaryByInputPackage>,
    validations_by_target: HashMap<String, ValidationsByInstallable>,
}

impl HistoryIndex {
    fn insert(&mut self, record: ApprovedBuildRecord) {
        let target_inputs = self
            .inputs_by_target
            .entry(record.target.clone())
            .or_default();
        for (package, entry) in &record.packages {
            let input = entry.input.as_deref().unwrap_or(&record.primary_input);
            *target_inputs
                .entry(package.clone())
                .or_default()
                .entry(input.to_owned())
                .or_default() += 1;
            if let Some(approved) = record.approved_primary(entry) {
                let packages = self
                    .primary_by_target
                    .entry(record.target.clone())
                    .or_default()
                    .entry(record.primary_input.clone())
                    .or_default();
                packages.insert(package.clone(), approved);
            }
        }
        if let (Some(installable), Some(identity)) = (&record.installable, &record.identity) {
            self.validations_by_target
                .entry(record.target.clone())
                .or_default()
                .entry(installable.clone())
                .or_default()
                .insert(identity.clone());
        }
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
    ) -> Result<Option<LastKnownGood>> {
        let index = self.load_index()?;
        Ok(index
            .primary_by_target
            .get(target)
            .and_then(|by_input| by_input.get(primary))
            .and_then(|packages| packages.get(package))
            .cloned())
    }

    fn primary_history_diagnostic(&self, target: &str, primary: &str, package: &str) -> String {
        let Ok(index) = self.load_index() else {
            return format!("no package history available for primary '{primary}'");
        };
        let counts = index
            .inputs_by_target
            .get(target)
            .and_then(|by_pkg| by_pkg.get(package));
        let mut total = 0usize;
        let mut sources = String::new();
        for (input, count) in counts.into_iter().flatten() {
            total += count;
            if !sources.is_empty() {
                sources.push_str(", ");
            }
            let _ = write!(sources, "{input}: {count}");
        }
        format!(
            "[{target}/{package}] {total} history record(s) [{sources}], no validated revision for primary '{primary}'"
        )
    }

    fn latest_for_target(&self, target: &str) -> Result<Option<ApprovedBuildRecord>> {
        let index = self.load_index()?;
        Ok(index.latest_by_target.get(target).cloned())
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

impl JsonlHistoryStore {
    fn commit_append_with(
        &mut self,
        mut prepared: PreparedHistoryAppend,
        record: &ApprovedBuildRecord,
        write_fn: impl FnOnce(&mut File, &[u8]) -> std::io::Result<()>,
        sync_fn: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> std::result::Result<(), HistoryCommitError> {
        let line = serde_json::to_string(record)?;
        let Some(mut state) = prepared.state.take() else {
            return Ok(());
        };
        state.created_new = false;

        let mut payload = String::with_capacity(line.len() + 2);
        if state.needs_leading_newline {
            payload.push('\n');
        }
        payload.push_str(&line);
        payload.push('\n');

        if let Err(write_err) = write_fn(&mut state.file, payload.as_bytes()) {
            let rollback_error = state
                .file
                .set_len(state.pre_write_len)
                .err()
                .map(|source| FsError::new("truncate", &state.path, source));
            return Err(HistoryCommitError::Write {
                path: state.path.clone(),
                write_error: FsError::new("write", &state.path, write_err),
                rollback_error,
            });
        }
        if let Err(sync_err) = sync_fn(&state.file) {
            *self.index.get_mut() = None;
            return Err(HistoryCommitError::Sync(FsError::new(
                "fsync",
                &state.path,
                sync_err,
            )));
        }

        if let Some(index) = self.index.get_mut().as_mut() {
            index.insert(record.clone());
        }
        Ok(())
    }
}

impl HistoryLedgerPort for JsonlHistoryStore {
    fn prepare_append(&mut self) -> Result<PreparedHistoryAppend> {
        // Reading first makes a build report the lines that it skips.
        drop(self.load_index()?);
        self.ensure_dir()?;
        let path = self.history_path();
        let existed = path.exists();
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
        let created_new = !existed && pre_write_len == 0;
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
                created_new,
            }),
        })
    }

    /// Append a record and update an already-loaded index in place.
    fn commit_append(
        &mut self,
        prepared: PreparedHistoryAppend,
        record: &ApprovedBuildRecord,
    ) -> std::result::Result<(), HistoryCommitError> {
        self.commit_append_with(
            prepared,
            record,
            |file, bytes| file.write_all(bytes),
            |file| file.sync_all(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::PackageSource;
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
            target: "host".to_string(),
            installable: None,
            identity: None,
            commit: Some("deadbeef".to_string()),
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
        reused.commit = Some("reused".into());
        reused.packages.get_mut("qutebrowser").unwrap().source = PackageSource::LastKnownGood;
        store.append(&reused).unwrap();
        let mut secondary = record(PackageSource::Input, "qutebrowser");
        secondary.commit = Some("later".into());
        secondary.packages.get_mut("qutebrowser").unwrap().input = Some("nixpkgs-stable".into());
        store.append(&secondary).unwrap();

        let store = JsonlHistoryStore::new(temp.path());
        let lkg = store
            .last_working_primary("host", "nixpkgs", "qutebrowser")
            .unwrap()
            .unwrap();
        assert_eq!(lkg.locked, locked());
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
    fn counts_input_records_without_approving_the_primary() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = JsonlHistoryStore::new(temp.path());
        let mut secondary = record(PackageSource::Input, "fclones");
        secondary.packages.get_mut("fclones").unwrap().input = Some("nixpkgs-stable".into());
        for _ in 0..15 {
            store.append(&secondary).unwrap();
        }
        let store = JsonlHistoryStore::new(temp.path());
        assert!(
            store
                .primary_history_diagnostic("host", "nixpkgs", "fclones")
                .contains("15 history record(s) [nixpkgs-stable: 15]")
        );
        assert!(
            store
                .last_working_primary("host", "nixpkgs", "fclones")
                .unwrap()
                .is_none()
        );
        let message = store.primary_history_diagnostic("host", "nixpkgs", "fclones");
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
                .latest_for_target("host")
                .expect("empty history")
                .is_none()
        );
        store
            .append(&record(PackageSource::Primary, "hello"))
            .expect("append");
        assert!(
            store
                .last_working_primary("host", "nixpkgs", "hello")
                .expect("indexed lookup")
                .is_some()
        );
        assert!(
            store
                .last_working_primary("host", "release", "hello")
                .expect("different primary input")
                .is_none()
        );
    }

    #[test]
    fn a_receipt_without_an_identity_still_serves_last_known_good() {
        let temp = tempfile::tempdir().unwrap();
        let store = JsonlHistoryStore::new(temp.path());
        let mut old = record(PackageSource::Primary, "hello");
        old.installable = Some("host".to_owned());
        let mut line = serde_json::to_value(&old).unwrap();
        // What an earlier nfu wrote where the identity is now.
        line["lockPair"] = serde_json::json!({
            "flakeLockBlake3": "0".repeat(64), "nfuLockBlake3": "0".repeat(64),
        });
        store.ensure_dir().unwrap();
        std::fs::write(store.history_path(), format!("{line}\n")).unwrap();

        assert!(
            store
                .last_working_primary("host", "nixpkgs", "hello")
                .unwrap()
                .is_some()
        );
        assert!(store.warning().is_none());
        let identity = BuildIdentity::new("", &BTreeMap::new(), "0".repeat(64)).unwrap();
        assert_eq!(
            store.validation("host", "host", &identity).unwrap(),
            Validation::Unknown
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
            .last_working_primary("host", "nixpkgs", "hello")
            .expect("indexed lookup")
            .expect("primary record");
        assert_eq!(lkg.locked, locked());
        assert_eq!(
            store
                .latest_for_target("host")
                .expect("latest lookup")
                .expect("latest record")
                .commit
                .as_deref(),
            Some("fallback-commit")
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
            .last_working_primary("host", "nixpkgs", "hello")
            .expect("lookup")
            .expect("entry");
        assert_eq!(lkg.locked, locked());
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
    fn commit_append_rolls_back_partial_write_and_distinguishes_fsync_error() {
        let first = record(PackageSource::Primary, "hello");
        let second = record(PackageSource::Primary, "world");

        let temp = tempfile::tempdir().unwrap();
        let mut store = JsonlHistoryStore::new(temp.path());
        store.append(&first).unwrap();
        let pre_len = fs::metadata(store.history_path()).unwrap().len();

        // Simulate partial write followed by I/O failure -> file truncated back to pre_len.
        let prep = store.prepare_append().unwrap();
        let err = store
            .commit_append_with(
                prep,
                &second,
                |file, bytes| {
                    file.write_all(&bytes[..10])?;
                    Err(std::io::Error::other("simulated disk full"))
                },
                |_| Ok(()),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            HistoryCommitError::Write {
                rollback_error: None,
                ..
            }
        ));
        assert_eq!(fs::metadata(store.history_path()).unwrap().len(), pre_len);

        // Subsequent append records cleanly without `}{` corruption.
        store.append(&second).unwrap();
        let reloaded = JsonlHistoryStore::new(temp.path());
        assert!(
            reloaded
                .last_working_primary("host", "nixpkgs", "world")
                .unwrap()
                .is_some()
        );

        // Simulate fsync failure -> HistoryCommitError::Sync returned and record stays on disk.
        drop(store.load_index().unwrap());
        let prep_sync = store.prepare_append().unwrap();
        let err_sync = store
            .commit_append_with(
                prep_sync,
                &first,
                |file, bytes| file.write_all(bytes),
                |_| Err(std::io::Error::other("simulated fsync EIO")),
            )
            .unwrap_err();
        assert!(matches!(err_sync, HistoryCommitError::Sync(_)));
        assert!(store.index.borrow().is_none());
    }

    #[test]
    fn skips_pinless_release_and_lkg_entries_while_accepting_primary() {
        for source in ["last-known-good", "release"] {
            let temp = tempfile::tempdir().unwrap();
            let store = JsonlHistoryStore::new(temp.path());
            store.ensure_dir().unwrap();
            let line = serde_json::json!({
                "schemaVersion": 1,
                "validatedAt": "2026-12-25T00:00:00Z",
                "target": "host",
                "commit": "deadbeef",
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
                        "source": source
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

        // Primary entry with `locked: null` and `commit: null` is accepted and resolves via primary_locked.
        let temp = tempfile::tempdir().unwrap();
        let store = JsonlHistoryStore::new(temp.path());
        store.ensure_dir().unwrap();
        let primary_line = serde_json::json!({
            "schemaVersion": 1,
            "validatedAt": "2026-12-25T00:00:00Z",
            "target": "host",
            "commit": null,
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
                    "locked": null
                }
            }
        });
        fs::write(store.history_path(), format!("{primary_line}\n")).unwrap();
        let lkg = store
            .last_working_primary("host", "nixpkgs", "hello")
            .expect("primary history should load")
            .expect("primary entry resolves");
        assert_eq!(lkg.locked, locked());
    }
}
