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

pub use effective_policy::{EffectivePolicy, ManagedPackage, parse_managed_packages};
pub use order::{FallbackStep, redacted_cache};
pub use repo_config::{PackageMode, PackagesConfig, RepoConfig, TargetConfig, TargetType};
