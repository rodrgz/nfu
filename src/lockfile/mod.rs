//! Pure parsers and transitions for `flake.lock` and `nfu.lock`.

#[derive(Debug, thiserror::Error)]
pub(crate) enum LockfileError {
    #[error("failed to parse or serialize JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub(crate) type Result<T> = std::result::Result<T, LockfileError>;

mod flake_lock;
mod nfu_lock;
mod transitions;

pub(crate) use flake_lock::{FlakeLock, LockedSource};
pub(crate) use nfu_lock::{NfuLock, OverrideEntry, OverrideReason, OverrideSource, TargetLock};
pub(crate) use transitions::{
    OverrideTransition, RemovalEvidence, TransitionKind, diff_transitions_with_evidence,
};

/// The override lock, always at the repository root.
pub(crate) const NFU_LOCK_FILE: &str = "nfu.lock";
