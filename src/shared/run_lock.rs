use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::failure::FailureKind;
use super::fs_atomic::FsError;

#[derive(Debug, Error)]
pub(crate) enum RunLockError {
    #[error(transparent)]
    Fs(#[from] FsError),
    #[error("another nfu instance is already running (lock held on '{path}')")]
    AlreadyHeld { path: PathBuf },
}

impl RunLockError {
    pub(crate) fn kind(&self) -> FailureKind {
        match self {
            Self::Fs(error) => error.kind(),
            Self::AlreadyHeld { .. } => FailureKind::Failure,
        }
    }
}

/// Holds the exclusive lock for one nfu run.
#[must_use = "dropping RunLock immediately releases the exclusive run lock"]
pub(crate) struct RunLock {
    _file: File,
}

impl RunLock {
    pub(crate) fn acquire(git_common_dir: &Path) -> Result<Self, RunLockError> {
        let directory = git_common_dir.join("nfu");
        fs::create_dir_all(&directory)
            .map_err(|error| FsError::new("create metadata directory", &directory, error))?;
        let path = directory.join("run.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| FsError::new("open run lock", &path, error))?;

        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(RunLockError::AlreadyHeld { path }),
            Err(TryLockError::Error(error)) => Err(RunLockError::Fs(FsError::new(
                "acquire run lock",
                &path,
                error,
            ))),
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
