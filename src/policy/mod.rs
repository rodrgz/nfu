//! Repository update policies.

#[derive(Debug, thiserror::Error)]
pub(crate) enum PolicyError {
    #[error("{0}")]
    Invalid(String),
}

pub(crate) type Result<T> = std::result::Result<T, PolicyError>;

mod effective_policy;
mod order;
mod repo_config;
mod target;

pub(crate) use effective_policy::{
    DiscoveredPackages, EffectivePolicy, ManagedPackage, PolicySource, parse_discovered_packages,
    parse_managed_packages,
};
pub(crate) use order::{CacheUrl, FallbackOrder, FallbackStep};
pub(crate) use repo_config::{EntryPolicy, PackageMode, PackagesConfig, RepoConfig};
pub(crate) use target::{TargetConfig, TargetType};
