use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::failure::{FailureKind, io_failure_kind};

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
    pub(crate) fn kind(&self) -> FailureKind {
        io_failure_kind(&self.source)
    }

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

/// Checks existing directory components without following symbolic links.
pub(crate) fn check_directory_path(root: &Path, relative: &Path) -> Result<(), FsError> {
    let mut path = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(invalid_relative_path(relative));
        };
        path.push(name);
        checked_metadata(&path, fs::Metadata::is_dir, "expected a directory")?;
    }
    Ok(())
}

/// Checks a repository-relative regular file path, allowing a missing destination.
pub(crate) fn check_file_path(root: &Path, relative: &Path) -> Result<(), FsError> {
    let (Some(parent), Some(name)) = (relative.parent(), relative.file_name()) else {
        return Err(invalid_relative_path(relative));
    };
    check_directory_path(root, parent)?;
    regular_file_metadata(&root.join(parent).join(name))?;
    Ok(())
}

fn invalid_relative_path(path: &Path) -> FsError {
    FsError::new(
        "resolve repository path",
        path,
        invalid("expected a relative path without '..'"),
    )
}

/// An error for a path that exists but cannot be used.
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn path_metadata(path: &Path) -> Result<Option<fs::Metadata>, FsError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(FsError::new("inspect path", path, error)),
    }
}

fn checked_metadata(
    path: &Path,
    expected: fn(&fs::Metadata) -> bool,
    description: &'static str,
) -> Result<Option<fs::Metadata>, FsError> {
    let Some(metadata) = path_metadata(path)? else {
        return Ok(None);
    };
    if expected(&metadata) {
        return Ok(Some(metadata));
    }
    let message = if metadata.is_symlink() {
        "symbolic links are not allowed"
    } else {
        description
    };
    Err(FsError::new("inspect path", path, invalid(message)))
}

fn regular_file_metadata(path: &Path) -> Result<Option<fs::Metadata>, FsError> {
    checked_metadata(path, fs::Metadata::is_file, "expected a regular file")
}

/// Opens an existing regular file without following a final symlink or blocking on a FIFO.
pub(crate) fn open_regular_file(path: &Path) -> Result<Option<(fs::File, fs::Metadata)>, FsError> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(FsError::new("open", path, error)),
    };
    let metadata = file
        .metadata()
        .map_err(|error| FsError::new("inspect open file", path, error))?;
    if !metadata.is_file() {
        return Err(FsError::new(
            "read",
            path,
            invalid("expected a regular file"),
        ));
    }
    Ok(Some((file, metadata)))
}

/// Reads the original bytes of a regular file if it exists.
pub(crate) fn read_regular_file(path: &Path) -> Result<Option<Vec<u8>>, FsError> {
    let Some((mut file, _)) = open_regular_file(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| FsError::new("read", path, error))?;
    Ok(Some(bytes))
}

/// Atomically replaces the destination with a temporary file in the same directory.
///
/// The temporary file is synced before the rename and inherits the permissions
/// of an existing destination.
pub(crate) fn atomic_write_file(dest: &Path, content: &str) -> Result<(), FsError> {
    atomic_write(dest, content.as_bytes(), false)
}

/// Atomically creates or replaces a regular file.
pub(crate) fn atomic_write_regular_file(dest: &Path, content: &[u8]) -> Result<(), FsError> {
    atomic_write(dest, content, true)
}

fn atomic_write(dest: &Path, content: &[u8], require_regular: bool) -> Result<(), FsError> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| FsError::new("create directory", parent, error))?;

    let metadata = if require_regular {
        regular_file_metadata(dest)?
    } else {
        path_metadata(dest)?
    };
    let target_permissions = metadata
        .filter(fs::Metadata::is_file)
        .map(|meta| meta.permissions());

    let mut builder = tempfile::Builder::new();
    builder.prefix(".nfu.tmp.");
    if target_permissions.is_none() {
        // Let the kernel apply the process umask at creation on every Unix host.
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder
        .tempfile_in(parent)
        .map_err(|error| FsError::new("create temporary file in", parent, error))?;
    temporary
        .write_all(content)
        .map_err(|error| FsError::new("write temporary file", temporary.path(), error))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| FsError::new("sync temporary file", temporary.path(), error))?;

    if let Some(permissions) = target_permissions {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(|error| {
                FsError::new("set temporary file permissions", temporary.path(), error)
            })?;
    }

    if require_regular {
        regular_file_metadata(dest)?;
    }
    temporary
        .persist(dest)
        .map_err(|error| FsError::new("replace atomically", dest, error.error))?;
    Ok(())
}

/// Returns the BLAKE3 hash for an existing file.
pub(crate) fn file_hash(path: &Path) -> Result<Option<blake3::Hash>, FsError> {
    let Some((file, _)) = open_regular_file(path)? else {
        return Ok(None);
    };
    let mut hasher = blake3::Hasher::new();
    hasher
        .update_reader(file)
        .map_err(|error| FsError::new("hash", path, error))?;
    Ok(Some(hasher.finalize()))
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
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("chmod 640");
        }

        let original = fs::metadata(&path).expect("metadata").permissions();
        atomic_write_file(&path, "new").expect("replacement");
        let updated = fs::metadata(&path).expect("updated metadata").permissions();

        assert_eq!(original, updated);
    }

    #[test]
    fn replacing_a_symlink_does_not_inherit_the_referent_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let link = temp.path().join("link");
        fs::write(&target, "original").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&target, &link).unwrap();
        atomic_write_file(&link, "replacement").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
        assert_eq!(fs::metadata(&link).unwrap().permissions().mode() & 0o111, 0);
    }

    #[test]
    fn missing_file_has_no_hash() {
        let temp = tempfile::tempdir().expect("temporary directory");
        assert_eq!(file_hash(&temp.path().join("missing")).expect("hash"), None);
    }

    #[test]
    fn hashing_requires_a_regular_open_file() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("link");
        let target = temp.path().join("target");
        fs::write(&target, "contents").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            file_hash(temp.path())
                .unwrap_err()
                .to_string()
                .contains("regular file")
        );
        assert!(file_hash(&link).is_err());
    }
}
