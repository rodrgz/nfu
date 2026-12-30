//! Runtime utilities shared by the core and adapters.

pub(crate) mod failure;
pub(crate) mod fs_atomic;
pub(crate) mod observer;
pub(crate) mod process;
pub(crate) mod run_lock;
pub(crate) mod signal;
pub(crate) mod time;

/// The first digits of a commit hash, for messages.
pub(crate) fn short_sha(sha: &str) -> &str {
    truncated(sha, 8)
}

/// The longest prefix of `text` that has at most `bytes` bytes.
pub(crate) fn truncated(text: &str, bytes: usize) -> &str {
    let end = (0..=bytes).rev().find(|&end| text.is_char_boundary(end));
    &text[..end.unwrap_or(0)]
}
