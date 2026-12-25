use std::path::{Path, PathBuf};

use crate::nixops::NixError;

pub type Result<T> = std::result::Result<T, NfuError>;

#[derive(Debug, thiserror::Error)]
pub enum NfuError {
    #[error("failed to {action} '{}': {source}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON parse/serialize error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("{0}")]
    Config(String),

    #[error("{0}")]
    Lockfile(String),

    #[error("{0}")]
    History(String),

    #[error("{0}")]
    Git(String),

    #[error("{0}")]
    Nix(#[from] NixError),

    #[error("operation interrupted by signal; temporary state cleaned up")]
    Interrupted,

    #[error("{0}")]
    Cli(#[from] clap::Error),

    #[error("{0}")]
    Engine(String),
}

impl NfuError {
    pub fn io(action: &'static str, path: impl AsRef<Path>, source: std::io::Error) -> Self {
        Self::Io {
            action,
            path: path.as_ref().to_path_buf(),
            source,
        }
    }
}
