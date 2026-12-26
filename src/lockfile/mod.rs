//! Pure parsers and transitions for `flake.lock` and `nfu.lock`.

#[derive(Debug, thiserror::Error)]
pub enum LockfileError {
    #[error("JSON parse/serialize error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, LockfileError>;

mod flake_lock;
mod nfu_lock;
mod transitions;

pub use flake_lock::{FlakeLock, LockedSource};
pub use nfu_lock::{NfuLock, OverrideEntry, OverrideReason, OverrideSource};
pub use transitions::{OverrideTransition, TransitionKind, diff_transitions};
