use std::collections::BTreeMap;
use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::repo_config::{
    FallbackConfig, InputsConfig, PackageMode, PackagePolicyOverride, PackagesConfig,
    RawBuildCommand, parse_primary, parse_secondary,
};
use super::{CacheUrl, FallbackOrder, FallbackStep, PolicyError, Result, TargetConfig};

/// The one place that the policy of a target is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PolicySource {
    /// `programs.nfu`, when the target enables the module.
    Module,
    /// The target's entry in `nfu.targets`, for every other target.
    Entry,
}

impl fmt::Display for PolicySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Module => "programs.nfu",
            Self::Entry => "nfu.targets",
        })
    }
}

/// The policy of a single target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EffectivePolicy {
    pub(crate) source: PolicySource,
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

/// A policy as Nix exports it, with the names of the module options. Every field
/// is required: a missing one means another format, not a default.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NixPolicy {
    #[serde(deserialize_with = "Option::deserialize")]
    build_command: Option<RawBuildCommand>,
    inputs: NixInputs,
    fallback: NixFallback,
    packages: NixPackages,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NixInputs {
    primary: String,
    #[serde(deserialize_with = "Option::deserialize")]
    secondary: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NixFallback {
    enable: bool,
    #[serde(deserialize_with = "deserialize_order")]
    order: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NixPackages {
    mode: PackageMode,
    include: Vec<String>,
    exclude: Vec<String>,
    policy: BTreeMap<String, NixPackagePolicy>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NixPackagePolicy {
    #[serde(deserialize_with = "Option::deserialize")]
    allow_local_build: Option<bool>,
    #[serde(deserialize_with = "Option::deserialize")]
    check_attr: Option<String>,
}

/// The error of serde would quote the value, and with it any secret of a cache
/// URL.
fn deserialize_order<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    Option::deserialize(deserializer)
        .map_err(|_| D::Error::custom("fallback.order must be a list of strings or null"))
}

impl NixPolicy {
    fn into_policy(self, source: PolicySource) -> Result<EffectivePolicy> {
        let build_command = match self.build_command {
            Some(command) => command.into_argv(&format!("{source}.buildCommand"))?,
            None => None,
        };
        let inputs = InputsConfig {
            primary: parse_primary(self.inputs.primary, &format!("{source}.inputs.primary"))?,
            secondary: self
                .inputs
                .secondary
                .map(parse_secondary)
                .transpose()?
                .flatten(),
        };
        let fallback = FallbackConfig {
            enable: self.fallback.enable,
            order: self
                .fallback
                .order
                .map(|order| FallbackOrder::parse(&order, &format!("{source}.fallback")))
                .transpose()?,
        };
        let policy = self.packages.policy.into_iter().map(|(attr, entry)| {
            let entry = PackagePolicyOverride {
                allow_local_build: entry.allow_local_build,
                check_attr: entry.check_attr,
            };
            (attr, entry)
        });
        let packages = PackagesConfig {
            mode: self.packages.mode,
            include: self.packages.include,
            exclude: self.packages.exclude,
            policy: policy.collect(),
        };
        Ok(EffectivePolicy {
            source,
            build_command,
            inputs,
            fallback,
            packages,
        })
    }
}

/// A spec that this nfu can't read comes from another version of the module.
fn spec_mismatch(problem: impl fmt::Display) -> PolicyError {
    // A serde message can quote a value, such as a cache URL with a password.
    let problem = CacheUrl::nixos_org().redact_in(&problem.to_string());
    PolicyError::Invalid(format!(
        "programs.nfu._internal.spec does not match this version of nfu ({problem}); the flake's nfu input and the nfu CLI are from different versions, so run `nix flake update nfu`"
    ))
}

impl EffectivePolicy {
    /// Reads what the enabled module of the target named `target` exports.
    pub(crate) fn from_nix_spec(spec: &Value, target: &str) -> Result<Self> {
        let Some(spec) = spec.as_object() else {
            return Err(spec_mismatch("it is not a JSON object"));
        };
        let mut fields = spec.clone();
        let version = fields.remove("version");
        if version.as_ref().and_then(Value::as_u64) != Some(1) {
            return Err(spec_mismatch(format!(
                "unsupported version {} (expected 1)",
                version.map_or_else(|| "missing".to_string(), |version| version.to_string())
            )));
        }
        // Absent or null unless the module applies the overlay itself.
        let overlay_target = fields.remove("target").unwrap_or_default();
        let overlay_target =
            Option::<String>::deserialize(overlay_target).map_err(spec_mismatch)?;
        let policy = NixPolicy::deserialize(Value::Object(fields)).map_err(spec_mismatch)?;
        if let Some(other) = overlay_target.filter(|other| other != target) {
            return Err(PolicyError::Invalid(format!(
                "programs.nfu.target is \"{other}\", but nfu is reading the target \"{target}\", so the overlay would not apply its overrides; set programs.nfu.target = \"{target}\", or rename the target in nfu.targets to \"{other}\""
            )));
        }
        policy.into_policy(PolicySource::Module)
    }

    /// For verbose output. The fallback order is printed on its own.
    pub(crate) fn describe(&self) -> String {
        format!(
            "policy from {}: inputs.primary={}, inputs.secondary={}, fallback.enable={}",
            self.source,
            self.inputs.primary,
            self.inputs.secondary.as_deref().unwrap_or("none"),
            self.fallback.enable
        )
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

impl TargetConfig {
    /// The policy of a target whose module is missing or disabled.
    pub(crate) fn entry_policy(&self) -> EffectivePolicy {
        EffectivePolicy {
            source: PolicySource::Entry,
            build_command: self.entry.build_command.clone(),
            inputs: self.entry.inputs.clone(),
            fallback: self.entry.fallback.clone(),
            packages: self.entry.packages.clone(),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{CacheUrl, FallbackStep::*, RepoConfig};

    fn nixos_org_cache() -> FallbackStep {
        Cache(CacheUrl::parse("https://cache.nixos.org").unwrap())
    }

    fn target(entry: Value) -> Result<TargetConfig> {
        let output = serde_json::json!({"targets": {"host": entry}});
        Ok(RepoConfig::from_output(output)?
            .targets
            .remove("host")
            .unwrap())
    }

    /// A target whose entry holds a policy, with `fallback` in it.
    fn config(fallback: Value) -> Result<TargetConfig> {
        target(serde_json::json!({
            "attr": "nixosConfigurations.host",
            "buildCommand": "nom",
            "inputs": {"primary": "rolling", "secondary": "stable"},
            "packages": {
                "include": ["qutebrowser"],
                "policy": {"qutebrowser": {"allowLocalBuild": true}}
            },
            "fallback": fallback,
        }))
    }

    #[test]
    fn rejects_invalid_order_entries() {
        for invalid in [
            &[][..],
            &["secondary"],
            &["primary", "primary"],
            &["primary", "binary_cache"],
            &["primary", "build", "build"],
            &["primary", "cache:https://x", "cache:https://x"],
            &["primary", "cache:foo"],
            &["primary", "cache:https:///missing"],
            &["primary", "cache:http://example.org:99999"],
            &["primary", "cache:https://bad host"],
            &["primary", "cache:file:///var/cache"],
        ] {
            assert!(
                config(serde_json::json!({"order": invalid})).is_err(),
                "{invalid:?}"
            );
        }
    }

    /// What the module exports when only `enable` is set.
    fn spec() -> Value {
        serde_json::json!({
            "version": 1,
            "target": null,
            "buildCommand": null,
            "inputs": {"primary": "nixpkgs", "secondary": null},
            "fallback": {"enable": true, "order": null},
            "packages": {"mode": "explicit", "include": [], "exclude": [], "policy": {}}
        })
    }

    /// `spec` with `value` at `pointer`, which may name a new key.
    fn spec_with(pointer: &str, value: Value) -> Value {
        let mut spec = spec();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        spec.pointer_mut(parent).unwrap()[key] = value;
        spec
    }

    fn module_policy(spec: &Value) -> Result<EffectivePolicy> {
        EffectivePolicy::from_nix_spec(spec, "host")
    }

    fn module_error(spec: &Value) -> String {
        module_policy(spec).expect_err("invalid spec").to_string()
    }

    #[test]
    fn ordered_policy_preserves_distinct_urls_and_redacts_secrets() {
        let url = "https://user:password@example.org:1234/cache?token=secret";
        let cfg = config(serde_json::json!({"order": [
            "primary",
            format!("cache:{url}"),
            "build",
            "cache:http://[::1]:8000",
            "last_known_good"
        ]}))
        .unwrap();
        let steps = cfg.entry_policy().fallback_steps();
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
        assert!(!cfg.entry_policy().describe().contains("secret"));

        let cache = format!("cache:{url}");
        for (pointer, value) in [
            // Not a list, not a structure, and a duplicate.
            ("/fallback/order", Value::from(cache.as_str())),
            ("/fallback", Value::from(cache.as_str())),
            (
                "/fallback/order",
                serde_json::json!(["primary", cache, cache]),
            ),
        ] {
            let err = module_error(&spec_with(pointer, value));
            for secret in ["password", "secret"] {
                assert!(!err.contains(secret), "{pointer} leaked {secret}: {err}");
            }
        }
    }

    #[test]
    fn module_spec_is_the_whole_policy() {
        // The defaults of the module.
        let policy = module_policy(&spec()).unwrap();
        assert_eq!(policy.source, PolicySource::Module);
        assert_eq!(policy.build_command, None);
        assert_eq!(policy.inputs.primary, "nixpkgs");
        assert_eq!(policy.inputs.secondary, None);
        assert!(policy.fallback.enable);
        assert_eq!(policy.fallback.order, None);
        assert_eq!(policy.packages.mode, PackageMode::Explicit);
        assert!(policy.packages.include.is_empty());
        assert!(policy.packages.policy.is_empty());
        assert_eq!(policy.fallback_steps(), [nixos_org_cache(), LastKnownGood]);
        assert!(policy.describe().starts_with("policy from programs.nfu: "));

        let policy = module_policy(&serde_json::json!({
            "version": 1,
            "buildCommand": "nom",
            "inputs": {"primary": "rolling", "secondary": "stable"},
            "fallback": {"enable": false, "order": ["primary", "build", "last_known_good"]},
            "packages": {
                "mode": "auto",
                "include": ["hello"],
                "exclude": ["fish"],
                "policy": {"hello": {"allowLocalBuild": true, "checkAttr": null}}
            }
        }))
        .unwrap();
        assert_eq!(
            policy.build_command,
            Some(
                [
                    "nom",
                    "build",
                    "--no-link",
                    "--no-update-lock-file",
                    "{target}"
                ]
                .map(String::from)
                .to_vec()
            )
        );
        assert_eq!(policy.inputs.secondary.as_deref(), Some("stable"));
        assert!(!policy.fallback.enable);
        assert_eq!(
            policy.fallback.order,
            Some(FallbackOrder::of(vec![Build, LastKnownGood]))
        );
        assert!(policy.fallback_steps().is_empty());
        assert_eq!(policy.packages.mode, PackageMode::Auto);
        assert_eq!(policy.packages.include, ["hello"]);
        assert_eq!(policy.packages.exclude, ["fish"]);
        assert_eq!(
            policy.packages.policy["hello"].allow_local_build,
            Some(true)
        );
    }

    #[test]
    fn entry_policy_is_the_whole_of_the_entry() {
        let policy = config(serde_json::json!({"enable": false}))
            .unwrap()
            .entry_policy();
        assert_eq!(policy.source, PolicySource::Entry);
        assert_eq!(policy.inputs.primary, "rolling");
        assert_eq!(policy.packages.include, ["qutebrowser"]);
        assert!(policy.fallback_steps().is_empty());
        assert!(policy.describe().starts_with("policy from nfu.targets: "));
    }

    #[test]
    fn module_spec_of_another_version_suggests_an_update() {
        let mut others = vec![
            serde_json::json!([]),
            serde_json::json!({}),
            // What the module exported when only explicit values went into it.
            serde_json::json!({
                "version": 1, "enable": true, "inputs": {}, "fallback": {}, "packages": {}
            }),
            spec_with("/version", 2.into()),
            spec_with("/version", "1".into()),
            spec_with("/enable", true.into()),
            spec_with("/inputs/primay", "test".into()),
            spec_with("/fallback/preferBinaryCache", false.into()),
            spec_with("/fallback/allowSecondary", false.into()),
            spec_with("/fallback/preferSecondaryOverLastKnownGood", true.into()),
            spec_with("/fallback/allowLastKnownGood", false.into()),
            spec_with("/fallback/remoteCacheCheck", true.into()),
            spec_with(
                "/fallback/remoteCaches",
                serde_json::json!(["https://cache.nixos.org"]),
            ),
            spec_with("/packages/policy", serde_json::json!({"hello": {}})),
        ];
        for pointer in [
            "/buildCommand",
            "/inputs",
            "/inputs/primary",
            "/inputs/secondary",
            "/fallback/enable",
            "/fallback/order",
            "/packages/mode",
            "/packages/include",
            "/packages/exclude",
            "/packages/policy",
        ] {
            let mut missing = spec();
            let (parent, key) = pointer.rsplit_once('/').unwrap();
            missing
                .pointer_mut(parent)
                .and_then(Value::as_object_mut)
                .unwrap()
                .remove(key);
            others.push(missing);
        }
        for other in others {
            let err = module_error(&other);
            assert!(err.contains("nix flake update nfu"), "{other}: {err}");
        }
    }

    #[test]
    fn module_overlay_target_must_be_the_target_that_is_read() {
        let mut without = spec();
        without.as_object_mut().unwrap().remove("target");
        module_policy(&without).unwrap();
        module_policy(&spec_with("/target", "host".into())).unwrap();

        let err = module_error(&spec_with("/target", "laptop".into()));
        for part in [
            r#""laptop""#,
            r#""host""#,
            r#"programs.nfu.target = "host""#,
        ] {
            assert!(err.contains(part), "{part}: {err}");
        }
    }

    #[test]
    fn module_spec_rejects_blank_inputs() {
        for (pointer, problem) in [
            (
                "/inputs/primary",
                "programs.nfu.inputs.primary cannot be empty",
            ),
            (
                "/inputs/secondary",
                "inputs.secondary cannot contain only whitespace",
            ),
        ] {
            let err = module_error(&spec_with(pointer, " ".into()));
            assert!(err.contains(problem), "{err}");
        }
    }

    #[test]
    fn locked_input_flags_fail_during_policy_parsing() {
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
                let entry = serde_json::json!({
                    "attr": "nixosConfigurations.host",
                    "buildCommand": ["nom", arg]
                });
                assert!(target(entry).unwrap_err().to_string().contains(flag));
                let spec = spec_with("/buildCommand", serde_json::json!(["nom", arg]));
                assert!(module_error(&spec).contains(flag));
            }
        }
    }

    #[test]
    fn order_only_fallback_rejects_legacy_keys_and_computes_default_steps() {
        for legacy_key in [
            "preferBinaryCache",
            "preferSecondaryOverLastKnownGood",
            "allowSecondary",
            "allowLastKnownGood",
            "remoteCacheCheck",
            "remoteCaches",
        ] {
            let mut fallback = serde_json::json!({});
            fallback[legacy_key] = true.into();
            let err = config(fallback).expect_err("legacy key must fail");
            let msg = err.to_string();
            assert!(msg.contains(legacy_key), "expected {legacy_key} in {msg}");
        }

        // Omitted order with secondary configured -> [Cache, LastKnownGood, Secondary]
        assert_eq!(
            config(serde_json::json!({}))
                .unwrap()
                .entry_policy()
                .fallback_steps(),
            vec![nixos_org_cache(), LastKnownGood, Secondary]
        );

        // Omitted order without secondary (or secondary = "") -> [Cache, LastKnownGood]
        let no_secondary = target(serde_json::json!({
            "attr": "nixosConfigurations.host",
            "inputs": {"primary": "nixpkgs", "secondary": ""}
        }))
        .unwrap();
        assert_eq!(
            no_secondary.entry_policy().fallback_steps(),
            vec![nixos_org_cache(), LastKnownGood]
        );

        // fallback.enable = false -> nothing after primary
        let disabled = config(serde_json::json!({"enable": false})).unwrap();
        assert!(disabled.entry_policy().fallback_steps().is_empty());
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
        let cfg = config(serde_json::json!({
            "enable": false,
            "order": ["primary", "cache:https://user:secret@cache.example.org?token=tok"]
        }))
        .unwrap();
        let policy = cfg.entry_policy();
        assert!(!policy.fallback.enable);
        assert!(policy.fallback_steps().is_empty());
        assert!(policy.has_sensitive_cache_urls());
    }
}
