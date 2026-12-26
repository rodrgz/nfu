//! Repository update policies.

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, PolicyError>;

mod effective_policy;
mod repo_config;

pub use effective_policy::{EffectivePolicy, ManagedPackage, parse_managed_packages};
pub use repo_config::{PackageMode, PackagesConfig, RepoConfig, TargetConfig, TargetType};
