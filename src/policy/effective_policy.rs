use serde::Deserialize;
use serde_json::Value;

use super::repo_config::{
    FallbackConfig, InputsConfig, PackagesConfig, RawBuildCommand, RawFallback, RawPackages,
    RepoConfig,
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
    secondary: Option<Option<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNixSpec {
    build_command: Option<RawBuildCommand>,
    #[serde(default)]
    inputs: RawNixInputs,
    #[serde(default)]
    fallback: RawFallback,
    #[serde(default)]
    packages: RawPackages,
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
            if primary.trim().is_empty() {
                return Err(PolicyError::Invalid(
                    "programs.nfu.inputs.primary cannot be empty".to_string(),
                ));
            }
            inputs.primary = primary;
        }
        if let Some(secondary) = parsed.inputs.secondary {
            inputs.secondary = secondary.filter(|value| !value.is_empty());
        }

        let mut fallback = base.fallback.clone();
        parsed.fallback.apply_to(&mut fallback);
        // Module defaults must respect these opt-outs in nfu.toml.
        fallback.enable &= base.fallback.enable;
        fallback.allow_secondary &= base.fallback.allow_secondary;

        let mut packages = PackagesConfig::default();
        parsed.packages.apply_to(&mut packages);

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
    use crate::policy::{PackageMode, TargetType};

    #[test]
    fn module_defaults_respect_toml_fallback_opt_outs() {
        let mut base = RepoConfig::parse_toml(
            r#"
[fallback]
enable = false
allow_secondary = false
[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
"#,
        )
        .unwrap();
        let spec = serde_json::json!({
            "inputs": { "secondary": "nixpkgs-stable" },
            "fallback": { "enable": true, "allowSecondary": true }
        });
        let policy = EffectivePolicy::from_nix_spec(&spec, &base).unwrap();
        assert!(!policy.fallback.enable);

        base.fallback.enable = true;
        let policy = EffectivePolicy::from_nix_spec(&spec, &base).unwrap();
        assert!(policy.fallback.enable);
        assert!(!policy.fallback.allow_secondary);
    }

    #[test]
    fn nix_spec_overrides_null_secondary_and_build_command() {
        let base = RepoConfig::parse_toml(
            r#"
[inputs]
secondary = "release"
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#,
        )
        .expect("valid base config");
        let spec = serde_json::json!({
            "buildCommand": "nom",
            "inputs": { "primary": "nixpkgs", "secondary": null },
            "fallback": {
                "enable": false,
                "preferBinaryCache": false,
                "preferSecondaryOverLastKnownGood": true,
                "allowSecondary": false,
                "allowLastKnownGood": false,
                "remoteCacheCheck": true,
                "remoteCaches": ["https://cache.nixos.org"]
            },
            "packages": { "mode": "auto", "exclude": ["fish"] }
        });
        let policy = EffectivePolicy::from_nix_spec(&spec, &base).expect("valid spec");
        assert!(policy.from_nix_module);
        assert_eq!(policy.inputs.secondary, None);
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
        assert!(!policy.fallback.enable);
        assert!(!policy.fallback.prefer_binary_cache);
        assert!(policy.fallback.prefer_secondary_over_last_known_good);
        assert!(!policy.fallback.allow_secondary);
        assert!(!policy.fallback.allow_last_known_good);
        assert!(policy.fallback.remote_cache_check);
        assert_eq!(
            policy.fallback.remote_caches,
            vec!["https://cache.nixos.org".to_string()]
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

    #[test]
    fn nix_spec_rejects_empty_primary_input() {
        let base = RepoConfig::parse_toml(
            r#"
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#,
        )
        .expect("valid base config");
        let spec = serde_json::json!({
            "inputs": { "primary": "  " }
        });
        let err = EffectivePolicy::from_nix_spec(&spec, &base).expect_err("empty primary");
        assert!(err.to_string().contains("inputs.primary cannot be empty"));
    }
}
