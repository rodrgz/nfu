use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::repo_config::{
    FallbackConfig, InputsConfig, PackagesConfig, RawBuildCommand, RawPackages, RepoConfig,
};
use super::{FallbackOrder, FallbackStep, PolicyError, Result};

/// Merged policy for a single target.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EffectivePolicy {
    pub(crate) diagnostics: Vec<String>,
    pub(crate) build_command: Option<Vec<String>>,
    pub(crate) inputs: InputsConfig,
    pub(crate) fallback: FallbackConfig,
    pub(crate) packages: PackagesConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DiscoveredPackages {
    pub(crate) packages: Vec<ManagedPackage>,
    pub(crate) unresolved: Vec<UnresolvedPackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnresolvedPackage {
    pub(crate) attr: Option<String>,
    pub(crate) check_attr: Option<String>,
    pub(crate) stage: String,
}

impl UnresolvedPackage {
    pub(crate) fn describe(&self, target: &str) -> String {
        let package = self.attr.as_ref().map_or_else(
            || "an unidentified package".into(),
            |attr| format!("package '{attr}'"),
        );
        format!(
            "discovery for target '{target}' could not classify {package} at {}",
            self.stage
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManagedPackage {
    pub(crate) attr: String,
    pub(crate) check_attr: String,
    pub(crate) allow_local_build: bool,
    pub(crate) eval_ok: bool,
    pub(crate) drv_path: String,
    pub(crate) version: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawNixInputs {
    primary: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_option")]
    secondary: Option<Option<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNixFallback {
    #[serde(default, deserialize_with = "deserialize_present_option")]
    order: Option<Option<Vec<String>>>,
    enable: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawNixSpec {
    #[serde(rename = "version")]
    _version: u64,
    #[serde(rename = "enable")]
    _enable: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_present_option")]
    build_command: Option<Option<RawBuildCommand>>,
    #[serde(default)]
    inputs: RawNixInputs,
    #[serde(default)]
    fallback: RawNixFallback,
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
        let version = spec.get("version").and_then(Value::as_u64);
        if version != Some(1) {
            return Err(PolicyError::Invalid(format!(
                "unsupported programs.nfu._internal.spec version {} (expected 1)",
                spec.get("version")
                    .map_or_else(|| "missing".to_string(), ToString::to_string)
            )));
        }
        let parsed = RawNixSpec::deserialize(spec).map_err(|err| {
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
            explicit.push("inputs.primary");
            inputs.primary =
                super::repo_config::parse_primary(primary, "programs.nfu.inputs.primary")?;
        }
        if let Some(secondary) = parsed.inputs.secondary {
            explicit.push("inputs.secondary");
            inputs.secondary = secondary
                .map(super::repo_config::parse_secondary)
                .transpose()?
                .flatten();
        }

        let mut fallback = base.fallback.clone();
        match parsed.fallback.order {
            Some(Some(order)) => {
                fallback.order = Some(FallbackOrder::parse(&order, "programs.nfu.fallback")?);
                explicit.push("order");
            }
            Some(None) => {
                fallback.order = None;
                explicit.push("order");
            }
            None => {}
        }
        if let Some(enable) = parsed.fallback.enable {
            fallback.enable = enable;
            explicit.push("enable");
        }
        let enable_conflict =
            base.explicit.contains(&"enable") && base.fallback.enable != fallback.enable;
        fallback.enable &= base.fallback.enable;

        let mut packages = base.packages.clone();
        parsed.packages.apply_to(&mut packages, &mut explicit);
        let mut diagnostics = base.diagnostics(&explicit, &inputs, &fallback);
        if enable_conflict {
            diagnostics.push("conflicting fallback.enable; applying the explicit opt-out".into());
        }
        if explicit.contains(&"order")
            && base.fallback.order.is_some()
            && base.fallback.order != fallback.order
        {
            diagnostics.push(
                "conflicting fallback.order lists; applying the complete programs.nfu list".into(),
            );
        }

        Ok(Self {
            diagnostics,
            build_command,
            inputs,
            fallback,
            packages,
        })
    }

    /// What to try after primary.
    pub(crate) fn fallback_steps(&self) -> Vec<FallbackStep> {
        self.fallback.steps(self.inputs.secondary.is_some())
    }

    pub(crate) fn has_sensitive_cache_urls(&self) -> bool {
        self.fallback
            .order
            .iter()
            .flat_map(FallbackOrder::steps)
            .any(|step| matches!(step, FallbackStep::Cache(url) if url.has_sensitive_components()))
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
        let enable_source = if !self.fallback.enable && self.explicit.contains(&"enable") {
            "nfu.toml"
        } else {
            origin("enable")
        };
        messages.push(format!(
            "fallback.enable={} ({enable_source})",
            fallback.enable
        ));
        messages.push(format!("fallback.order from {}", origin("order")));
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

pub(crate) fn parse_discovered_packages(value: &Value) -> Result<DiscoveredPackages> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawDiscoveryReport {
        packages: Value,
        incomplete: bool,
        unresolved: Vec<UnresolvedPackage>,
    }
    let raw = RawDiscoveryReport::deserialize(value).map_err(|err| {
        PolicyError::Invalid(format!("invalid discovered packages report: {err}"))
    })?;
    if raw.incomplete == raw.unresolved.is_empty()
        || raw.unresolved.iter().any(|failure| {
            failure.stage.trim().is_empty()
                || failure
                    .attr
                    .as_ref()
                    .is_some_and(|attr| attr.trim().is_empty())
                || failure
                    .check_attr
                    .as_ref()
                    .is_some_and(|attr| attr.trim().is_empty() || failure.attr.is_none())
        })
    {
        return Err(PolicyError::Invalid(
            "inconsistent discovered packages report".into(),
        ));
    }
    Ok(DiscoveredPackages {
        packages: parse_managed_packages(&raw.packages)?,
        unresolved: raw.unresolved,
    })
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

    fn nixos_org_cache() -> FallbackStep {
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap())
    }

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
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#
        ))
    }

    #[test]
    fn rejects_invalid_order_entries() {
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
    }

    #[test]
    fn ordered_policy_preserves_distinct_urls_and_redacts_secrets() {
        let url = "https://user:password@example.org:1234/cache?token=secret";
        let cfg = config(&format!(
            "order = ['primary','cache:{url}','build','cache:http://[::1]:8000','last_known_good']"
        ))
        .unwrap();
        let steps = cfg.fallback_policy().fallback_steps();
        assert_eq!(
            steps,
            vec![
                Cache(CacheUrl::parse(url).unwrap()),
                Build,
                Cache(CacheUrl::parse("http://[::1]:8000").unwrap()),
                LastKnownGood
            ]
        );
        assert_eq!(steps[0].to_string(), "cache:https://example.org:1234");
        let spec = serde_json::json!({"version":1,"fallback":{"order":["primary"]}});
        let policy = EffectivePolicy::from_nix_spec(&spec, &cfg).unwrap();
        assert!(policy.fallback_steps().is_empty());
        assert!(
            policy
                .diagnostics
                .iter()
                .any(|msg| msg.contains("conflict") && msg.contains("programs.nfu"))
        );
        assert!(!policy.diagnostics.join(" ").contains("secret"));
    }

    #[test]
    fn module_spec_requires_version_1_and_merges_explicit_fields_only() {
        let cfg = config("order = ['primary', 'last_known_good']").unwrap();

        // Missing version or version != 1 (such as 2) must be rejected.
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"version": 2}),
            serde_json::json!({"version": "1"}),
        ] {
            let err = EffectivePolicy::from_nix_spec(&bad, &cfg)
                .expect_err("unsupported spec version must fail");
            assert!(err.to_string().contains("version"), "{err}");
        }

        // Minimal v1 spec omits packages/inputs/fallback -> inherits TOML values.
        let omitted = EffectivePolicy::from_nix_spec(&serde_json::json!({"version": 1}), &cfg)
            .expect("v1 spec with omitted fields");
        assert_eq!(omitted.inputs.primary, "rolling");
        assert_eq!(omitted.inputs.secondary.as_deref(), Some("stable"));
        assert_eq!(omitted.build_command, cfg.build_command);
        assert_eq!(omitted.packages.include, ["qutebrowser"]);
        assert_eq!(omitted.fallback_steps(), [LastKnownGood]);

        // Explicit defaults in v1 (such as `include = []`, `secondary = null`, `buildCommand = null`) override TOML.
        let explicit = serde_json::json!({
            "version": 1,
            "inputs": {"primary": "nixpkgs", "secondary": null},
            "buildCommand": null,
            "fallback": {"order": ["primary", "cache:https://cache.example.org"]},
            "packages": {"include": []}
        });
        let policy = EffectivePolicy::from_nix_spec(&explicit, &cfg).unwrap();
        assert_eq!(policy.inputs.primary, "nixpkgs");
        assert_eq!(policy.inputs.secondary, None);
        assert_eq!(policy.build_command, None);
        assert_eq!(
            policy.fallback_steps(),
            [Cache(CacheUrl::parse("https://cache.example.org").unwrap())]
        );
        assert!(policy.packages.include.is_empty());
        assert_eq!(
            policy.packages.policy["qutebrowser"].allow_local_build,
            Some(true)
        );
        assert!(
            policy
                .diagnostics
                .iter()
                .any(|m| m.contains("conflicting fallback.order"))
        );
    }

    #[test]
    fn module_defaults_respect_toml_fallback_opt_outs() {
        let mut base = RepoConfig::parse_toml(
            r#"
[fallback]
enable = false
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#,
        )
        .unwrap();
        let spec = serde_json::json!({
            "version": 1,
            "inputs": { "secondary": "nixpkgs-stable" },
            "fallback": { "enable": true }
        });
        let policy = EffectivePolicy::from_nix_spec(&spec, &base).unwrap();
        assert!(!policy.fallback.enable);
        assert!(
            policy
                .diagnostics
                .iter()
                .any(|line| line.contains("conflicting fallback.enable"))
        );
        assert!(policy.fallback_steps().is_empty());

        base.fallback.enable = true;
        let disabled = serde_json::json!({"version":1, "fallback":{"enable":false}});
        let policy = EffectivePolicy::from_nix_spec(&disabled, &base).unwrap();
        assert!(
            policy
                .diagnostics
                .iter()
                .any(|line| line.contains("conflicting fallback.enable"))
        );
        let policy = EffectivePolicy::from_nix_spec(&spec, &base).unwrap();
        assert!(policy.fallback.enable);
        assert_eq!(
            policy.fallback_steps(),
            [nixos_org_cache(), LastKnownGood, Secondary]
        );
    }

    #[test]
    fn rejects_blank_attributes_and_unknown_module_settings() {
        let host = "[targets.host]\ntype = \"nixos\"\nattr = \"nixosConfigurations.host\"";
        let base = RepoConfig::parse_toml(host).unwrap();
        for invalid in [
            host.replace("nixosConfigurations.host", " "),
            format!("{host}\npkgs_attr = \"\""),
            format!("[inputs]\nsecondary = \"  \"\n{host}"),
        ] {
            assert!(RepoConfig::parse_toml(&invalid).is_err());
        }
        let enabled = serde_json::json!({"version":1,"enable":true});
        EffectivePolicy::from_nix_spec(&enabled, &base).unwrap();
        for spec in [
            serde_json::json!({"version": 1, "buildComand": "nom"}),
            serde_json::json!({"version": 1, "inputs": {"primay": "test"}}),
            serde_json::json!({"version": 1, "inputs": {"secondary": " "}}),
        ] {
            assert!(EffectivePolicy::from_nix_spec(&spec, &base).is_err());
        }
    }

    #[test]
    fn locked_input_flags_fail_during_policy_parsing() {
        let raw = "[targets.host]\ntype = \"nixos\"\nattr = \"nixosConfigurations.host\"";
        let base = RepoConfig::parse_toml(raw).unwrap();
        for flag in [
            "--update-input",
            "--override-input",
            "--override-flake",
            "--recreate-lock-file",
            "--reference-lock-file",
            "--output-lock-file",
            "--write-lock-file",
            "--commit-lock-file",
        ] {
            for arg in [flag.to_string(), format!("{flag}=value")] {
                let toml = format!("build_command = [\"nom\", \"{arg}\"]\n{raw}");
                assert!(
                    RepoConfig::parse_toml(&toml)
                        .unwrap_err()
                        .to_string()
                        .contains(flag)
                );
                let spec = serde_json::json!({"version": 1, "buildCommand": ["nom", arg]});
                assert!(
                    EffectivePolicy::from_nix_spec(&spec, &base)
                        .unwrap_err()
                        .to_string()
                        .contains(flag)
                );
            }
        }
    }

    #[test]
    fn nix_spec_overrides_null_secondary_and_build_command() {
        let base = RepoConfig::parse_toml(
            r#"
[inputs]
secondary = "release"
[fallback]
order = ["primary", "secondary"]
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#,
        )
        .expect("valid base config");
        let spec = serde_json::json!({
            "version": 1,
            "buildCommand": "nom",
            "inputs": { "primary": "nixpkgs", "secondary": null },
            "fallback": {
                "enable": false,
                "order": ["primary", "build", "last_known_good"]
            },
            "packages": { "mode": "auto", "exclude": ["fish"] }
        });
        let policy = EffectivePolicy::from_nix_spec(&spec, &base).expect("valid spec");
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
        assert_eq!(
            policy.fallback.order,
            Some(FallbackOrder::of(vec![Build, LastKnownGood]))
        );
        assert!(policy.fallback_steps().is_empty());
        assert_eq!(policy.packages.mode, PackageMode::Auto);
        assert_eq!(policy.packages.exclude, vec!["fish".to_string()]);
        assert_eq!(base.targets["host"].target_type, TargetType::Nixos);
    }

    #[test]
    fn order_only_fallback_rejects_legacy_keys_and_computes_default_steps() {
        for legacy_toml_key in [
            "prefer_binary_cache = false",
            "prefer_secondary_over_last_known_good = true",
            "allow_secondary = false",
            "allow_last_known_good = false",
            "remote_cache_check = true",
            r#"remote_caches = ["https://cache.nixos.org"]"#,
        ] {
            let err = config(legacy_toml_key).expect_err("legacy TOML key must fail");
            let msg = err.to_string();
            let key_name = legacy_toml_key.split([' ', '=']).next().unwrap();
            assert!(msg.contains(key_name), "expected {key_name} in {msg}");
        }

        let base = config("").unwrap();
        for legacy_nix_key in [
            serde_json::json!({"version": 1, "fallback": {"preferBinaryCache": false}}),
            serde_json::json!({"version": 1, "fallback": {"preferSecondaryOverLastKnownGood": true}}),
            serde_json::json!({"version": 1, "fallback": {"allowSecondary": false}}),
            serde_json::json!({"version": 1, "fallback": {"allowLastKnownGood": false}}),
            serde_json::json!({"version": 1, "fallback": {"remoteCacheCheck": true}}),
            serde_json::json!({"version": 1, "fallback": {"remoteCaches": ["https://cache.nixos.org"]}}),
        ] {
            assert!(
                EffectivePolicy::from_nix_spec(&legacy_nix_key, &base).is_err(),
                "legacy nix key must fail: {legacy_nix_key}"
            );
        }

        // Omitted order with secondary configured -> [Cache, LastKnownGood, Secondary]
        assert_eq!(
            base.fallback_policy().fallback_steps(),
            vec![nixos_org_cache(), LastKnownGood, Secondary]
        );

        // Omitted order without secondary (or secondary = "") -> [Cache, LastKnownGood]
        let no_secondary = RepoConfig::parse_toml(
            r#"
[inputs]
primary = "nixpkgs"
secondary = ""
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#,
        )
        .unwrap();
        assert_eq!(
            no_secondary.fallback_policy().fallback_steps(),
            vec![nixos_org_cache(), LastKnownGood]
        );

        // Nix module overrides secondary = null and order = null -> clears inherited order/secondary
        let with_order = config("order = ['primary', 'secondary']").unwrap();
        let cleared = EffectivePolicy::from_nix_spec(
            &serde_json::json!({
                "version": 1,
                "inputs": { "secondary": null },
                "fallback": { "order": null }
            }),
            &with_order,
        )
        .unwrap();
        assert_eq!(cleared.inputs.secondary, None);
        assert_eq!(cleared.fallback.order, None);
        assert_eq!(
            cleared.fallback_steps(),
            vec![nixos_org_cache(), LastKnownGood]
        );

        // fallback.enable = false -> nothing after primary
        let disabled = config("enable = false").unwrap();
        assert!(disabled.fallback_policy().fallback_steps().is_empty());
    }

    #[test]
    fn discovery_report_distinguishes_absence_and_unresolved_packages() {
        let empty = serde_json::json!({"packages": [], "incomplete": false, "unresolved": []});
        assert_eq!(
            parse_discovered_packages(&empty).unwrap(),
            DiscoveredPackages::default()
        );
        let partial = serde_json::json!({
            "packages": [{"attr": "healthy", "evalOk": true}],
            "incomplete": true,
            "unresolved": [
                {"attr": "hello", "checkAttr": "hello.fhs", "stage": "meta.position"},
                {"attr": null, "checkAttr": null, "stage": "home-manager.users"}
            ]
        });
        let report = parse_discovered_packages(&partial).unwrap();
        assert_eq!(report.packages[0].attr, "healthy");
        assert_eq!(report.unresolved[0].attr.as_deref(), Some("hello"));
        assert_eq!(
            report.unresolved[0].check_attr.as_deref(),
            Some("hello.fhs")
        );
        assert_eq!(report.unresolved[1].attr, None);
        for mut invalid in [empty, partial.clone()] {
            invalid["incomplete"] = (!invalid["incomplete"].as_bool().unwrap()).into();
            assert!(parse_discovered_packages(&invalid).is_err());
        }
        let mut invalid = partial;
        invalid["unresolved"][1]["checkAttr"] = "unattributed".into();
        assert!(parse_discovered_packages(&invalid).is_err());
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
    fn has_sensitive_cache_urls_checks_order_even_when_fallback_disabled() {
        let cfg = config(
            "enable = false\norder = ['primary', 'cache:https://user:secret@cache.example.org?token=tok']",
        )
        .unwrap();
        let policy = cfg.fallback_policy();
        assert!(!policy.fallback.enable);
        assert!(policy.fallback_steps().is_empty());
        assert!(policy.has_sensitive_cache_urls());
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
            "version": 1,
            "inputs": { "primary": "  " }
        });
        let err = EffectivePolicy::from_nix_spec(&spec, &base).expect_err("empty primary");
        assert!(err.to_string().contains("inputs.primary cannot be empty"));
    }
}
