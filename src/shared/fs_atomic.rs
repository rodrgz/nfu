use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Errors from filesystem operations.
#[derive(Debug, Error)]
#[error("failed to {action} '{path}': {source}")]
pub(crate) struct FsError {
    action: &'static str,
    path: PathBuf,
    #[source]
    source: std::io::Error,
}

impl FsError {
    pub(crate) fn new(
        action: &'static str,
        path: impl AsRef<Path>,
        source: std::io::Error,
    ) -> Self {
        Self {
            action,
            path: path.as_ref().to_path_buf(),
            source,
        }
    }
}

/// Reject links, including dangling ones, before accessing a lock or mirroring a path.
pub(crate) fn check_path(root: &Path, relative: &Path) -> Result<(), FsError> {
    let mut path = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(FsError::new(
                "resolve repository path",
                relative,
                std::io::Error::other("expected a relative path without '..'"),
            ));
        };
        path.push(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() => {
                return Err(FsError::new(
                    "resolve repository path",
                    &path,
                    std::io::Error::other("symbolic links are not allowed"),
                ));
            }
            Ok(_) => (),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => return Err(FsError::new("inspect repository path", path, err)),
        }
    }
    Ok(())
}

/// Atomically replaces the destination with a temporary file in the same directory.
///
/// The temporary file is synced before the rename and inherits the permissions
/// of an existing destination.
pub(crate) fn atomic_write_file(dest: &Path, content: &str) -> Result<(), FsError> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| FsError::new("create directory", parent, error))?;

    let target_permissions = match fs::metadata(dest) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(FsError::new("inspect existing destination", dest, error)),
    };

    let mut temporary = tempfile::Builder::new()
        .prefix(".nfu.tmp.")
        .tempfile_in(parent)
        .map_err(|error| FsError::new("create temporary file in", parent, error))?;
    temporary
        .write_all(content.as_bytes())
        .map_err(|error| FsError::new("write temporary file", temporary.path(), error))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| FsError::new("sync temporary file", temporary.path(), error))?;

    let permissions = target_permissions.unwrap_or_else(default_new_file_permissions);
    temporary
        .as_file()
        .set_permissions(permissions)
        .map_err(|error| FsError::new("set temporary file permissions", temporary.path(), error))?;

    temporary
        .persist(dest)
        .map_err(|error| FsError::new("replace atomically", dest, error.error))?;
    Ok(())
}

fn default_new_file_permissions() -> fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    let umask = read_process_umask().unwrap_or(0o022);
    fs::Permissions::from_mode(0o666 & !umask)
}

#[cfg(target_os = "linux")]
fn read_process_umask() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(raw) = line.strip_prefix("Umask:") {
            return u32::from_str_radix(raw.trim(), 8).ok();
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
const fn read_process_umask() -> Option<u32> {
    // Non-Linux Unix targets (e.g. Darwin) do not expose `/proc/self/status`;
    // fall back to the conventional `0o022` umask without mutating process-global state.
    None
}

/// Returns the BLAKE3 hash for an existing file.
pub(crate) fn file_hash(path: &Path) -> Result<Option<blake3::Hash>, FsError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(blake3::hash(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(FsError::new("read", path, error)),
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

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let expected_new = 0o666 & !read_process_umask().unwrap_or(0o022);
            assert_eq!(
                fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
                expected_new
            );
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("chmod 640");
        }

        let original = fs::metadata(&path).expect("metadata").permissions();
        atomic_write_file(&path, "new").expect("replacement");
        let updated = fs::metadata(&path).expect("updated metadata").permissions();

        assert_eq!(original, updated);
    }

    #[test]
    fn missing_file_has_no_hash() {
        let temp = tempfile::tempdir().expect("temporary directory");
        assert_eq!(file_hash(&temp.path().join("missing")).expect("hash"), None);
    }
}
