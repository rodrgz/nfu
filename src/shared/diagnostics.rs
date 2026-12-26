use std::path::{Path, PathBuf};

use super::fs_atomic::{self, FsError};

/// Stores the most recent failure diagnostic.
pub struct DiagnosticLog {
    meta_dir: PathBuf,
}

impl DiagnosticLog {
    pub fn new(git_common_dir: &Path) -> Self {
        Self {
            meta_dir: git_common_dir.join("nfu"),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.meta_dir.join("last-failure.log")
    }

    pub(crate) fn write(&self, content: &str) -> Result<PathBuf, FsError> {
        let path = self.path();
        fs_atomic::atomic_write_file(&path, content)?;
        Ok(path)
    }

    pub(crate) fn clear(&self) {
        let _ = std::fs::remove_file(self.path());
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
        assert_eq!(
            fs::read_to_string(path).expect("read diagnostic"),
            "actual stderr\n"
        );
        log.clear();
        assert!(!log.path().exists());
        log.clear();
    }
}
