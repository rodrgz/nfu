use serde::Deserialize;
use serde_json::Value;

use super::repo_config::{
    FallbackConfig, FallbackStrategy, InputsConfig, LegacyFallbackOptions, PackagesConfig,
    RawBuildCommand, RawFallback, RawPackages, RepoConfig,
};
use super::{PolicyError, Result, redacted_cache};

/// Merged policy for a single target.
#[derive(Debug, Clone)]
pub(crate) struct EffectivePolicy {
    pub(crate) from_nix_module: bool,
    pub(crate) merged_discovery: bool,
    pub(crate) diagnostics: Vec<String>,
    pub(crate) build_command: Option<Vec<String>>,
    pub(crate) inputs: InputsConfig,
    pub(crate) fallback: FallbackConfig,
    pub(crate) packages: PackagesConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManagedPackage {
    pub(crate) attr: String,
    pub(crate) check_attr: String,
    pub(crate) allow_local_build: bool,
    pub(crate) eval_ok: bool,
    pub(crate) drv_path: String,
    pub(crate) version: String,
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
    #[serde(default, deserialize_with = "deserialize_present_option")]
    build_command: Option<Option<RawBuildCommand>>,
    #[serde(default)]
    inputs: RawNixInputs,
    #[serde(default)]
    fallback: RawFallback,
    #[serde(default)]
    packages: RawPackages,
}

impl EffectivePolicy {
    pub(crate) fn from_nix_spec(spec: &Value, base: &RepoConfig) -> Result<Self> {
        if !spec.is_object() {
            return Err(PolicyError::Invalid(
                "programs.nfu._internal.spec must be a JSON object".to_string(),
            ));
        }
        let legacy_module = spec.get("version").and_then(Value::as_u64) == Some(1);
        let parsed: RawNixSpec = if legacy_module {
            let mut stripped = spec.clone();
            strip_v1_defaults(&mut stripped);
            serde_json::from_value(stripped)
        } else {
            RawNixSpec::deserialize(spec)
        }
        .map_err(|err| {
            PolicyError::Invalid(format!("invalid programs.nfu._internal.spec: {err}"))
        })?;

        let mut explicit = Vec::new();
        if parsed.build_command.is_some() {
            explicit.push("build_command");
        }
        let build_command = match parsed.build_command {
            Some(Some(command)) => command.into_argv("programs.nfu.buildCommand")?,
            Some(None) => None,
            None => base.build_command.clone(),
        };

        let mut inputs = base.inputs.clone();
        if let Some(primary) = parsed.inputs.primary {
            if primary.trim().is_empty() {
                return Err(PolicyError::Invalid(
                    "programs.nfu.inputs.primary cannot be empty".to_string(),
                ));
            }
            explicit.push("inputs.primary");
            inputs.primary = primary;
        }
        if let Some(secondary) = parsed.inputs.secondary {
            explicit.push("inputs.secondary");
            inputs.secondary = secondary.filter(|value| !value.is_empty());
        }

        let mut fallback = base.fallback.clone();
        parsed
            .fallback
            .apply_to(&mut fallback, "programs.nfu.fallback", &mut explicit)?;
        fallback.enable &= base.fallback.enable;
        fallback.allow_secondary &= base.fallback.allow_secondary;
        fallback.allow_last_known_good &= base.fallback.allow_last_known_good;

        let mut packages = base.packages.clone();
        parsed.packages.apply_to(&mut packages, &mut explicit);
        let mut diagnostics = base.diagnostics(&explicit, &inputs, &fallback);
        if explicit.contains(&"order")
            && base.fallback.is_ordered()
            && base.fallback.strategy != fallback.strategy
        {
            diagnostics.push(
                "conflicting fallback.order lists; applying the complete programs.nfu list".into(),
            );
        }

        Ok(Self {
            from_nix_module: true,
            merged_discovery: !legacy_module,
            diagnostics,
            build_command,
            inputs,
            fallback,
            packages,
        })
    }
}

// Version 1 exported every option including defaults. Only non-default values
// can be distinguished from defaults in those older module exports.
fn strip_v1_defaults(spec: &mut Value) {
    let defaults = serde_json::json!({
        "inputs": {"primary": "nixpkgs", "secondary": null},
        "fallback": {
            "enable": true, "preferBinaryCache": true,
            "preferSecondaryOverLastKnownGood": false, "allowSecondary": true,
            "allowLastKnownGood": true, "remoteCacheCheck": false, "remoteCaches": []
        },
        "packages": {"mode": "explicit", "include": [], "exclude": [], "policy": {}}
    });
    let Some(fields) = spec.as_object_mut() else {
        return;
    };
    if fields.get("buildCommand").is_some_and(Value::is_null) {
        fields.remove("buildCommand");
    }
    for (group, options) in fields {
        if let Some(options) = options.as_object_mut() {
            let group_defaults = defaults.get(group.as_str());
            options.retain(|name, value| {
                group_defaults
                    .and_then(|d| d.get(name.as_str()))
                    .is_none_or(|default_val| value != default_val)
            });
        }
    }
}

impl RepoConfig {
    pub(super) fn diagnostics(
        &self,
        module: &[&str],
        inputs: &InputsConfig,
        fallback: &FallbackConfig,
    ) -> Vec<String> {
        let origin = |name: &str| {
            if module.contains(&name) {
                "programs.nfu"
            } else if self.explicit.contains(&name) {
                "nfu.toml"
            } else {
                "default"
            }
        };
        let mut messages = vec![format!(
            "inputs.primary={} ({}), inputs.secondary={} ({})",
            inputs.primary,
            origin("inputs.primary"),
            inputs.secondary.as_deref().unwrap_or("none"),
            origin("inputs.secondary")
        )];
        for key in [
            "build_command",
            "packages.mode",
            "packages.include",
            "packages.exclude",
            "packages.policy",
        ] {
            messages.push(format!("{key} from {}", origin(key)));
        }
        let mut flag = |name: &str, value: bool, base: bool, veto: bool| {
            let source = if veto && !base && self.explicit.contains(&name) {
                "nfu.toml"
            } else {
                origin(name)
            };
            messages.push(format!("fallback.{name}={value} ({source})"));
            if base != value && module.contains(&name) && self.explicit.contains(&name) {
                messages.push(format!("conflicting fallback.{name}; applying {source}"));
            }
        };
        flag("enable", fallback.enable, self.fallback.enable, true);
        flag(
            "allow_secondary",
            fallback.allow_secondary,
            self.fallback.allow_secondary,
            true,
        );
        flag(
            "allow_last_known_good",
            fallback.allow_last_known_good,
            self.fallback.allow_last_known_good,
            true,
        );
        match &fallback.strategy {
            FallbackStrategy::Ordered(_) => {
                messages.push(format!("fallback.order from {}", origin("order")));
            }
            FallbackStrategy::Legacy(legacy) => {
                let default_legacy = LegacyFallbackOptions::default();
                let base_legacy = match &self.fallback.strategy {
                    FallbackStrategy::Legacy(base) => base,
                    FallbackStrategy::Ordered(_) => &default_legacy,
                };
                flag(
                    "prefer_binary_cache",
                    legacy.prefer_binary_cache,
                    base_legacy.prefer_binary_cache,
                    false,
                );
                flag(
                    "prefer_secondary_over_last_known_good",
                    legacy.prefer_secondary_over_last_known_good,
                    base_legacy.prefer_secondary_over_last_known_good,
                    false,
                );
                flag(
                    "remote_cache_check",
                    legacy.remote_cache_check,
                    base_legacy.remote_cache_check,
                    false,
                );
                let caches = legacy
                    .remote_caches
                    .iter()
                    .map(|url| redacted_cache(url))
                    .collect::<Vec<_>>();
                messages.push(format!(
                    "fallback.remote_caches={caches:?} ({})",
                    origin("remote_caches")
                ));
                if self.explicit.contains(&"remote_caches")
                    && module.contains(&"remote_caches")
                    && base_legacy.remote_caches != legacy.remote_caches
                {
                    messages.push(
                        "conflicting remote_caches; applying programs.nfu.fallback.remoteCaches"
                            .into(),
                    );
                }
            }
        }
        messages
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

pub(crate) fn parse_managed_packages(value: &Value) -> Result<Vec<ManagedPackage>> {
    let raw = Vec::<RawManagedPackage>::deserialize(value).map_err(|err| {
        PolicyError::Invalid(format!("invalid discovered packages payload: {err}"))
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
    use crate::policy::{CacheUrl, FallbackStep::*, PackageMode, TargetType};

    fn config(fallback: &str) -> Result<RepoConfig> {
        RepoConfig::parse_toml(&format!(
            r#"
build_command = "nom"
[inputs]
primary = "rolling"
secondary = "stable"
[packages]
include = ["qutebrowser"]
[packages.policy.qutebrowser]
allow_local_build = true
[fallback]
{fallback}
[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
"#
        ))
    }

    #[test]
    fn rejects_invalid_order_and_migration_conflicts() {
        for invalid in [
            "[]",
            r#"["secondary"]"#,
            r#"["primary","primary"]"#,
            r#"["primary", "binary_cache"]"#,
            r#"["primary", "build", "build"]"#,
            r#"["primary","cache:https://x","cache:https://x"]"#,
            r#"["primary","cache:foo"]"#,
            r#"["primary","cache:https:///missing"]"#,
            r#"["primary","cache:http://example.org:99999"]"#,
            r#"["primary","cache:https://bad host"]"#,
            r#"["primary","cache:file:///var/cache"]"#,
        ] {
            assert!(config(&format!("order = {invalid}")).is_err(), "{invalid}");
        }
        let err = config("order = ['primary']\nallow_secondary = false\nremote_caches = []")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("allow_secondary")
                && err.contains("remote_caches")
                && err.contains("migrate")
        );
        let spec = serde_json::json!({"fallback":{"order":["primary"],"remoteCacheCheck":false}});
        let err = EffectivePolicy::from_nix_spec(&spec, &config("").unwrap()).unwrap_err();
        assert!(err.to_string().contains("remote_cache_check"));
    }

    #[test]
    fn ordered_policy_preserves_distinct_urls_and_redacts_secrets() {
        let url = "https://user:password@example.org:1234/cache?token=secret";
        let cfg = config(&format!(
            "order = ['primary','cache:{url}','build','cache:http://[::1]:8000','last_known_good']"
        ))
        .unwrap();
        let steps = cfg.fallback.steps();
        assert_eq!(
            steps,
            vec![
                Primary,
                Cache(CacheUrl::parse(url).unwrap()),
                Build,
                Cache(CacheUrl::parse("http://[::1]:8000").unwrap()),
                LastKnownGood
            ]
        );
        assert_eq!(steps[1].to_string(), "cache:https://example.org:1234");
        let spec = serde_json::json!({"fallback":{"order":["primary"]}});
        let policy = EffectivePolicy::from_nix_spec(&spec, &cfg).unwrap();
        assert_eq!(policy.fallback.steps(), [Primary]);
        assert!(
            policy
                .diagnostics
                .iter()
                .any(|msg| msg.contains("conflict") && msg.contains("programs.nfu"))
        );
        assert!(!policy.diagnostics.join(" ").contains("secret"));
    }

    #[test]
    fn order_does_not_inherit_legacy_permissions_or_checks() {
        let cfg = config(
            "prefer_binary_cache = false\nallow_secondary = false\nremote_cache_check = true",
        )
        .unwrap();
        let spec =
            serde_json::json!({"fallback":{"order":["primary","secondary","last_known_good"]}});
        let policy = EffectivePolicy::from_nix_spec(&spec, &cfg).unwrap();
        assert_eq!(policy.fallback.steps(), [Primary, LastKnownGood]);
        assert!(policy.fallback.prefer_binary_cache());
        assert!(!policy.fallback.remote_cache_check());

        let cfg = config("order = ['primary','build','last_known_good']").unwrap();
        let spec = serde_json::json!({"fallback":{"allowLastKnownGood":false,"allowSecondary":true,"remoteCacheCheck":true}});
        let policy = EffectivePolicy::from_nix_spec(&spec, &cfg).unwrap();
        assert_eq!(policy.fallback.steps(), [Primary, Build]);
        assert!(!policy.fallback.remote_cache_check());
    }

    #[test]
    fn omitted_and_explicit_module_fields_preserve_their_meaning() {
        let cfg = config("prefer_binary_cache = false\nremote_cache_check = true\nremote_caches = ['https://cache.example.org']").unwrap();
        for spec in [
            serde_json::json!({"version":2}),
            serde_json::json!({"version":1, "inputs":{"primary":"nixpkgs","secondary":null},"buildCommand":null,"fallback":{"preferBinaryCache":true,"remoteCacheCheck":false,"remoteCaches":[]}}),
        ] {
            let policy = EffectivePolicy::from_nix_spec(&spec, &cfg).unwrap();
            assert_eq!(policy.inputs.primary, "rolling");
            assert_eq!(policy.inputs.secondary.as_deref(), Some("stable"));
            assert_eq!(policy.build_command, cfg.build_command);
            assert!(!policy.fallback.prefer_binary_cache());
            assert!(policy.fallback.remote_cache_check());
            assert_eq!(
                policy.fallback.remote_caches(),
                ["https://cache.example.org"]
            );
            assert_eq!(policy.packages.include, ["qutebrowser"]);
        }

        let spec = serde_json::json!({
            "version":2, "inputs":{"primary":"nixpkgs","secondary":null}, "buildCommand":null,
            "fallback":{"preferBinaryCache":true,"remoteCacheCheck":false,"remoteCaches":[]},
            "packages":{"include":[]}
        });
        let policy = EffectivePolicy::from_nix_spec(&spec, &cfg).unwrap();
        assert_eq!(policy.inputs.primary, "nixpkgs");
        assert_eq!(policy.inputs.secondary, None);
        assert_eq!(policy.build_command, None);
        assert!(policy.fallback.prefer_binary_cache());
        assert!(!policy.fallback.remote_cache_check());
        assert!(policy.fallback.remote_caches().is_empty());
        assert!(policy.packages.include.is_empty());
        assert_eq!(
            policy.packages.policy["qutebrowser"].allow_local_build,
            Some(true)
        );
        assert!(
            policy
                .diagnostics
                .iter()
                .any(|m| m.contains("conflicting remote_caches"))
        );
    }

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
        assert!(!policy.fallback.prefer_binary_cache());
        assert!(matches!(
            &policy.fallback.strategy,
            FallbackStrategy::Legacy(legacy) if legacy.prefer_secondary_over_last_known_good
        ));
        assert!(!policy.fallback.allow_secondary);
        assert!(!policy.fallback.allow_last_known_good);
        assert!(policy.fallback.remote_cache_check());
        assert_eq!(policy.fallback.remote_caches(), ["https://cache.nixos.org"]);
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
