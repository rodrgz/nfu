use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RunLockError {
    #[error("failed to {action} '{path}': {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("another nfu instance is already running (lock held on '{path}')")]
    AlreadyHeld { path: PathBuf },
}

impl RunLockError {
    fn io(action: &'static str, path: impl AsRef<Path>, source: std::io::Error) -> Self {
        Self::Io {
            action,
            path: path.as_ref().to_path_buf(),
            source,
        }
    }
}

/// Holds the exclusive lock for one nfu run.
pub struct RunLock {
    _file: File,
}

impl RunLock {
    pub fn acquire(git_common_dir: &Path) -> Result<Self, RunLockError> {
        let directory = git_common_dir.join("nfu");
        fs::create_dir_all(&directory)
            .map_err(|error| RunLockError::io("create metadata directory", &directory, error))?;
        let path = directory.join("run.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| RunLockError::io("open run lock", &path, error))?;

        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(RunLockError::AlreadyHeld { path }),
            Err(TryLockError::Error(error)) => {
                Err(RunLockError::io("acquire run lock", &path, error))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_concurrent_runs() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let _first = RunLock::acquire(temp.path()).expect("first lock");
        let second = RunLock::acquire(temp.path());
        assert!(matches!(second, Err(RunLockError::AlreadyHeld { .. })));
    }
}
