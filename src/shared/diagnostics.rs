use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::fs_atomic::{self, FsError};

#[derive(Debug, Error)]
pub enum DiagnosticError {
    #[error(transparent)]
    Filesystem(#[from] FsError),
    #[error("failed to create diagnostic directory '{path}': {source}")]
    Directory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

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

    pub fn ensure_dir(&self) -> Result<(), DiagnosticError> {
        fs::create_dir_all(&self.meta_dir).map_err(|source| DiagnosticError::Directory {
            path: self.meta_dir.clone(),
            source,
        })
    }

    pub fn write(&self, content: &str) -> Result<PathBuf, DiagnosticError> {
        self.ensure_dir()?;
        let path = self.path();
        fs_atomic::atomic_write_file(&path, content)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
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
    }
}
