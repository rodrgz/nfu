use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Errors from reading or atomically replacing files.
#[derive(Debug, Error)]
pub enum FsError {
    #[error("failed to {action} '{path}': {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl FsError {
    pub fn io(action: &'static str, path: impl AsRef<Path>, source: std::io::Error) -> Self {
        Self::Io {
            action,
            path: path.as_ref().to_path_buf(),
            source,
        }
    }
}

/// Atomically replaces the destination with a temporary file in the same directory.
///
/// The temporary file is synced before the rename and inherits the permissions
/// of an existing destination.
pub fn atomic_write_bytes(dest: &Path, content: &[u8]) -> Result<(), FsError> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| FsError::io("create directory", parent, error))?;

    let target_permissions = fs::metadata(dest)
        .ok()
        .map(|metadata| metadata.permissions());

    let mut temporary = tempfile::Builder::new()
        .prefix(".nfu.tmp.")
        .tempfile_in(parent)
        .map_err(|error| FsError::io("create temporary file in", parent, error))?;
    temporary
        .write_all(content)
        .map_err(|error| FsError::io("write temporary file", temporary.path(), error))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| FsError::io("sync temporary file", temporary.path(), error))?;

    if let Some(permissions) = target_permissions {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(|error| {
                FsError::io("set temporary file permissions", temporary.path(), error)
            })?;
    }

    temporary
        .persist(dest)
        .map_err(|error| FsError::io("replace atomically", dest, error.error))?;
    Ok(())
}

/// Text variant of [`atomic_write_bytes`].
pub fn atomic_write_file(dest: &Path, content: &str) -> Result<(), FsError> {
    atomic_write_bytes(dest, content.as_bytes())
}

/// Returns the BLAKE3 hash for an existing file.
pub fn file_hash(path: &Path) -> Result<Option<blake3::Hash>, FsError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(blake3::hash(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(FsError::io("read", path, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_atomically_and_hashes_contents() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("nested/file.txt");

        atomic_write_file(&path, "hello world").expect("atomic write");

        assert_eq!(fs::read_to_string(&path).expect("contents"), "hello world");
        assert_eq!(
            file_hash(&path).expect("hash"),
            Some(blake3::hash(b"hello world"))
        );
    }

    #[test]
    fn preserves_destination_permissions() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("file.txt");
        atomic_write_file(&path, "old").expect("initial write");

        let original = fs::metadata(&path).expect("metadata").permissions();
        atomic_write_file(&path, "new").expect("replacement");
        let updated = fs::metadata(&path).expect("updated metadata").permissions();

        assert_eq!(original.readonly(), updated.readonly());
    }

    #[test]
    fn missing_file_has_no_hash() {
        let temp = tempfile::tempdir().expect("temporary directory");
        assert_eq!(file_hash(&temp.path().join("missing")).expect("hash"), None);
    }
}
