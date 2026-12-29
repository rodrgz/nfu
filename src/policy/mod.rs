//! Repository update policies.

#[derive(Debug, thiserror::Error)]
pub(crate) enum PolicyError {
    #[error(transparent)]
    Toml(#[from] toml::de::Error),

    #[error("failed to parse JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub(crate) type Result<T> = std::result::Result<T, PolicyError>;

mod effective_policy;
mod order;
mod repo_config;
mod target;

pub(crate) use effective_policy::{
    DiscoveredPackages, EffectivePolicy, ManagedPackage, parse_discovered_packages,
    parse_managed_packages,
};
pub(crate) use order::{CacheUrl, FallbackStep, redact_cache_url_in, redacted_cache};
pub(crate) use repo_config::{PackageMode, PackagesConfig, RepoConfig};
pub(crate) use target::{TargetConfig, TargetType};
