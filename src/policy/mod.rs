//! Repository update policies.

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error(transparent)]
    Toml(#[from] toml::de::Error),

    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, PolicyError>;

mod effective_policy;
mod order;
mod repo_config;
mod target;

pub use effective_policy::{EffectivePolicy, ManagedPackage, parse_managed_packages};
pub use order::{CacheUrl, FallbackStep, redacted_cache};
pub use repo_config::{PackageMode, PackagesConfig, RepoConfig};
pub use target::{TargetConfig, TargetType};
