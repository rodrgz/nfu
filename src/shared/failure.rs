//! Why a run failed. Each error reports one of these, and only the CLI turns it
//! into an exit status.

use std::io;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FailureKind {
    /// Any failure that no other kind describes.
    Failure,
    /// The network or a binary cache gave no answer, so nothing was decided.
    Network,
    /// This machine failed to do the work, so nothing was decided.
    Machine,
    /// No source that the policy allows serves every package.
    NoAcceptableSource,
    /// A signal stopped the run.
    Interrupted,
}

/// The kind of an error from the file system. A file of the wrong type, or with
/// content that cannot be used, says nothing bad about the machine.
pub(crate) fn io_failure_kind(error: &io::Error) -> FailureKind {
    match error.kind() {
        io::ErrorKind::AlreadyExists
        | io::ErrorKind::InvalidData
        | io::ErrorKind::InvalidInput
        | io::ErrorKind::IsADirectory
        | io::ErrorKind::NotADirectory => FailureKind::Failure,
        // `ErrorKind` has no stable variant for a symbolic link loop, which is
        // also what opening a link without following it reports.
        _ if error.raw_os_error() == Some(libc::ELOOP) => FailureKind::Failure,
        _ => FailureKind::Machine,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_failing_file_system_is_a_machine_failure() {
        for code in [libc::EACCES, libc::ENOSPC, libc::EROFS, libc::EIO] {
            assert_eq!(
                io_failure_kind(&io::Error::from_raw_os_error(code)),
                FailureKind::Machine,
                "{code}"
            );
        }
        for code in [libc::EISDIR, libc::ENOTDIR, libc::ELOOP, libc::EEXIST] {
            assert_eq!(
                io_failure_kind(&io::Error::from_raw_os_error(code)),
                FailureKind::Failure,
                "{code}"
            );
        }
    }
}
