use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use super::repo_config::{
    FallbackConfig, InputsConfig, PackageMode, PackagePolicyOverride, PackagesConfig,
    RawBuildCommand, RepoConfig,
};
use super::{PolicyError, Result};

/// Effective policy for one target, sourced either from Nix
/// `programs.nfu._internal.spec` or from `nfu.toml`.
#[derive(Debug, Clone)]
pub struct EffectivePolicy {
    pub from_nix_module: bool,
    pub build_command: Option<Vec<String>>,
    pub inputs: InputsConfig,
    pub fallback: FallbackConfig,
    pub packages: PackagesConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedPackage {
    pub attr: String,
    pub check_attr: String,
    pub allow_local_build: bool,
    pub eval_ok: bool,
    pub drv_path: String,
    pub version: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNixInputs {
    primary: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_option")]
    stable: Option<Option<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNixFallback {
    enable: Option<bool>,
    prefer_binary_cache: Option<bool>,
    allow_stable: Option<bool>,
    allow_last_known_good: Option<bool>,
    remote_cache_check: Option<bool>,
    remote_caches: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNixPackages {
    mode: Option<PackageMode>,
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    policy: Option<BTreeMap<String, PackagePolicyOverride>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNixSpec {
    build_command: Option<RawBuildCommand>,
    #[serde(default)]
    inputs: RawNixInputs,
    #[serde(default)]
    fallback: RawNixFallback,
    #[serde(default)]
    packages: RawNixPackages,
}

impl EffectivePolicy {
    pub fn from_nix_spec(spec: &Value, base: &RepoConfig) -> Result<Self> {
        if !spec.is_object() {
            return Err(PolicyError::Invalid(
                "programs.nfu._internal.spec must be a JSON object".to_string(),
            ));
        }
        let parsed: RawNixSpec = serde_json::from_value(spec.clone()).map_err(|err| {
            PolicyError::Invalid(format!("invalid programs.nfu._internal.spec: {}", err))
        })?;

        let build_command = match parsed.build_command {
            Some(command) => command.into_argv("programs.nfu.buildCommand")?,
            None => base.build_command.clone(),
        };

        let mut inputs = base.inputs.clone();
        if let Some(primary) = parsed.inputs.primary {
            inputs.primary = primary;
        }
        if let Some(stable) = parsed.inputs.stable {
            inputs.stable = stable.filter(|value| !value.is_empty());
        }

        let mut fallback = base.fallback.clone();
        if let Some(value) = parsed.fallback.enable {
            fallback.enable = value;
        }
        if let Some(value) = parsed.fallback.prefer_binary_cache {
            fallback.prefer_binary_cache = value;
        }
        if let Some(value) = parsed.fallback.allow_stable {
            fallback.allow_stable = value;
        }
        if let Some(value) = parsed.fallback.allow_last_known_good {
            fallback.allow_last_known_good = value;
        }
        if let Some(value) = parsed.fallback.remote_cache_check {
            fallback.remote_cache_check = value;
        }
        if let Some(caches) = parsed.fallback.remote_caches {
            fallback.remote_caches = caches;
        }

        let mut packages = PackagesConfig::default();
        if let Some(mode) = parsed.packages.mode {
            packages.mode = mode;
        }
        if let Some(include) = parsed.packages.include {
            packages.include = include;
        }
        if let Some(exclude) = parsed.packages.exclude {
            packages.exclude = exclude;
        }
        if let Some(policy) = parsed.packages.policy {
            packages.policy = policy;
        }

        Ok(Self {
            from_nix_module: true,
            build_command,
            inputs,
            fallback,
            packages,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawManagedPackage {
    attr: String,
    check_attr: Option<String>,
    #[serde(default)]
    allow_local_build: bool,
    #[serde(default)]
    eval_ok: bool,
    #[serde(default)]
    drv_path: String,
    #[serde(default)]
    version: String,
}

pub fn parse_managed_packages(value: &Value) -> Result<Vec<ManagedPackage>> {
    let raw: Vec<RawManagedPackage> = serde_json::from_value(value.clone()).map_err(|err| {
        PolicyError::Invalid(format!("invalid discovered packages payload: {}", err))
    })?;
    Ok(raw
        .into_iter()
        .map(|package| {
            let check_attr = package.check_attr.unwrap_or_else(|| package.attr.clone());
            ManagedPackage {
                attr: package.attr,
                check_attr,
                allow_local_build: package.allow_local_build,
                eval_ok: package.eval_ok,
                drv_path: package.drv_path,
                version: package.version,
            }
        })
        .collect())
}

fn deserialize_present_option<'de, T, D>(
    deserializer: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{RepoConfig, TargetType};

    #[test]
    fn nix_spec_overrides_null_stable_and_build_command() {
        let base = RepoConfig::parse_toml(
            r#"
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#,
        )
        .expect("valid base config");
        let spec = serde_json::json!({
            "buildCommand": "nom",
            "inputs": { "primary": "nixpkgs", "stable": null },
            "fallback": { "remoteCacheCheck": true, "remoteCaches": ["https://cache.nixos.org"] },
            "packages": { "mode": "auto", "exclude": ["fish"] }
        });
        let policy = EffectivePolicy::from_nix_spec(&spec, &base).expect("valid spec");
        assert!(policy.from_nix_module);
        assert_eq!(policy.inputs.stable, None);
        assert_eq!(
            policy.build_command,
            Some(vec![
                "nom".to_string(),
                "build".to_string(),
                "--no-link".to_string(),
                "--no-update-lock-file".to_string(),
                "{target}".to_string(),
            ])
        );
        assert_eq!(policy.packages.mode, PackageMode::Auto);
        assert_eq!(policy.packages.exclude, vec!["fish".to_string()]);
        assert_eq!(base.targets["host"].target_type, TargetType::Nixos);
    }

    #[test]
    fn managed_packages_default_check_attr_to_attr() {
        let packages = parse_managed_packages(&serde_json::json!([
            { "attr": "hello", "evalOk": true }
        ]))
        .expect("valid package payload");
        assert_eq!(packages[0].check_attr, "hello");
    }
}
