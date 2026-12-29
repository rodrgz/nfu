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

    let target_permissions = match fs::symlink_metadata(dest) {
        Ok(metadata) => metadata.is_file().then(|| metadata.permissions()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(FsError::new("inspect existing destination", dest, error)),
    };

    let mut builder = tempfile::Builder::new();
    builder.prefix(".nfu.tmp.");
    if target_permissions.is_none() {
        use std::os::unix::fs::PermissionsExt;
        // Let the kernel apply the process umask at creation on every Unix host.
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder
        .tempfile_in(parent)
        .map_err(|error| FsError::new("create temporary file in", parent, error))?;
    temporary
        .write_all(content.as_bytes())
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

    temporary
        .persist(dest)
        .map_err(|error| FsError::new("replace atomically", dest, error.error))?;
    Ok(())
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
}
