use std::path::{Path, PathBuf};

use crate::shared::fs_atomic::{self, FsError};
use crate::transaction::workspace::DiagnosticStorePort;

/// Stores the most recent failure diagnostic under `.git/nfu/last-failure.log`.
pub(crate) struct DiagnosticLog {
    meta_dir: PathBuf,
}

impl DiagnosticLog {
    pub(crate) fn new(git_common_dir: &Path) -> Self {
        Self {
            meta_dir: git_common_dir.join("nfu"),
        }
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.meta_dir.join("last-failure.log")
    }
}

impl DiagnosticStorePort for DiagnosticLog {
    fn existing_path(&self) -> Option<PathBuf> {
        let path = self.path();
        path.exists().then_some(path)
    }

    fn write(&self, content: &str) -> Result<PathBuf, FsError> {
        let path = self.path();
        fs_atomic::atomic_write_file(&path, content)?;
        Ok(path)
    }

    fn clear(&self) {
        match std::fs::remove_file(self.path()) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            // Best-effort cleanup after a successful run; failing to remove a
            // stale diagnostic file must not invalidate a completed promotion.
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn writes_diagnostic_in_nfu_directory() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let log = DiagnosticLog::new(temp.path());

        let path = log.write("actual stderr\n").expect("write diagnostic");

        assert_eq!(path, temp.path().join("nfu/last-failure.log"));
        assert_eq!(log.existing_path().as_deref(), Some(path.as_path()));
        assert_eq!(
            fs::read_to_string(path).expect("read diagnostic"),
            "actual stderr\n"
        );
        log.clear();
        assert!(log.existing_path().is_none());
        log.clear();
    }
}
