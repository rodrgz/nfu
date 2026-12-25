use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::error::{NfuError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetType {
    Nixos,
    Darwin,
    HomeManager,
    FlakeAttr,
}

impl TargetType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nixos => "nixos",
            Self::Darwin => "darwin",
            Self::HomeManager => "home-manager",
            Self::FlakeAttr => "flake-attr",
        }
    }

    pub fn build_installable(&self, attr: &str) -> String {
        match self {
            Self::Nixos => format!(".#{}.config.system.build.toplevel", attr),
            Self::Darwin => format!(".#{}.system", attr),
            Self::HomeManager => format!(".#{}.activationPackage", attr),
            Self::FlakeAttr => format!(".#{}", attr),
        }
    }

    pub fn pkgs_attr_root(&self, attr: &str, custom_pkgs_attr: Option<&str>) -> Option<String> {
        if let Some(p) = custom_pkgs_attr {
            return Some(format!(".#{}", p));
        }
        match self {
            Self::Nixos | Self::Darwin | Self::HomeManager => Some(format!(".#{}.pkgs", attr)),
            Self::FlakeAttr => None,
        }
    }

    pub fn pkg_installable(
        &self,
        attr: &str,
        custom_pkgs_attr: Option<&str>,
        pkg_check_attr: &str,
    ) -> Result<String> {
        let root = self.pkgs_attr_root(attr, custom_pkgs_attr).ok_or_else(|| {
            NfuError::Config(format!(
                "target '{}' of type 'flake-attr' requires 'pkgs_attr' to probe packages",
                attr
            ))
        })?;
        Ok(format!("{}.{}", root, pkg_check_attr))
    }

    pub fn spec_installable(&self, attr: &str) -> Option<String> {
        match self {
            Self::Nixos | Self::Darwin | Self::HomeManager => {
                Some(format!(".#{}.config.programs.nfu._internal.spec", attr))
            }
            Self::FlakeAttr => None,
        }
    }

    pub fn supports_module_discovery(&self) -> bool {
        matches!(self, Self::Nixos | Self::Darwin | Self::HomeManager)
    }
}

#[derive(Debug, Clone)]
pub struct InputsConfig {
    pub primary: String,
    pub stable: Option<String>,
}

impl Default for InputsConfig {
    fn default() -> Self {
        Self {
            primary: "nixpkgs".to_string(),
            stable: Some("nixpkgs-stable".to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FallbackConfig {
    pub enable: bool,
    pub prefer_binary_cache: bool,
    pub allow_stable: bool,
    pub allow_last_known_good: bool,
    pub remote_cache_check: bool,
    pub remote_caches: Vec<String>,
}

impl Default for FallbackConfig {
    fn default() -> Self {
        Self {
            enable: true,
            prefer_binary_cache: true,
            allow_stable: true,
            allow_last_known_good: true,
            remote_cache_check: false,
            remote_caches: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PackageMode {
    #[default]
    Explicit,
    Auto,
}

impl PackageMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "explicit" => Ok(Self::Explicit),
            "auto" => Ok(Self::Auto),
            other => Err(NfuError::Config(format!(
                "unsupported packages.mode '{}' (expected 'explicit' or 'auto')",
                other
            ))),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PackagePolicyOverride {
    #[serde(default, alias = "allowLocalBuild")]
    pub allow_local_build: Option<bool>,
    #[serde(default, alias = "checkAttr")]
    pub check_attr: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PackagesConfig {
    pub mode: PackageMode,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub policy: BTreeMap<String, PackagePolicyOverride>,
}

#[derive(Debug, Clone)]
pub struct TargetConfig {
    pub name: String,
    pub target_type: TargetType,
    pub attr: String,
    pub pkgs_attr: Option<String>,
    pub checks: bool,
}

#[derive(Debug, Clone)]
pub struct RepoConfig {
    pub version: i64,
    pub lock_file: String,
    pub build_command: Option<Vec<String>>,
    pub inputs: InputsConfig,
    pub fallback: FallbackConfig,
    pub packages: PackagesConfig,
    pub targets: BTreeMap<String, TargetConfig>,
}

/// Effective policy for one target, sourced either from Nix `programs.nfu._internal.spec`
/// or from `nfu.toml`.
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

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawBuildCommand {
    Shorthand(String),
    Argv(Vec<String>),
}

impl RawBuildCommand {
    fn into_argv(self, field_name: &str) -> Result<Option<Vec<String>>> {
        match self {
            Self::Shorthand(s) => {
                if s.trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(expand_binary_shorthand(s.trim())))
                }
            }
            Self::Argv(argv) => {
                if argv.is_empty() || argv[0].trim().is_empty() {
                    return Err(NfuError::Config(format!(
                        "{} list must contain a non-empty executable",
                        field_name
                    )));
                }
                Ok(Some(argv))
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawTomlInputs {
    primary: Option<String>,
    stable: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawTomlFallback {
    enable: Option<bool>,
    prefer_binary_cache: Option<bool>,
    allow_stable: Option<bool>,
    allow_last_known_good: Option<bool>,
    remote_cache_check: Option<bool>,
    remote_caches: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawTomlPackages {
    mode: Option<PackageMode>,
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    policy: Option<BTreeMap<String, PackagePolicyOverride>>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct RawTomlTarget {
    #[serde(rename = "type")]
    target_type: TargetType,
    attr: String,
    pkgs_attr: Option<String>,
    #[serde(default = "default_true")]
    checks: bool,
}

#[derive(Debug, Deserialize)]
struct RawRepoConfig {
    version: Option<i64>,
    lock_file: Option<String>,
    build_command: Option<RawBuildCommand>,
    #[serde(default)]
    inputs: RawTomlInputs,
    #[serde(default)]
    fallback: RawTomlFallback,
    #[serde(default)]
    packages: RawTomlPackages,
    targets: Option<BTreeMap<String, RawTomlTarget>>,
}

impl RepoConfig {
    pub fn load_from_repo(repo_root: &Path) -> Result<Self> {
        let path = repo_root.join("nfu.toml");
        let raw = fs::read_to_string(&path).map_err(|e| {
            NfuError::Config(format!(
                "failed to read '{}': {} (run `nfu init` to initialize this repository)",
                path.display(),
                e
            ))
        })?;
        Self::parse_toml(&raw)
    }

    pub fn parse_toml(raw: &str) -> Result<Self> {
        let parsed: RawRepoConfig = toml::from_str(raw)?;
        let version = parsed.version.unwrap_or(1);
        if version != 1 {
            return Err(NfuError::Config(format!(
                "nfu.toml: unsupported version {} (expected 1)",
                version
            )));
        }
        let lock_file = parsed.lock_file.unwrap_or_else(|| "nfu.lock".to_string());
        let build_command = match parsed.build_command {
            None => None,
            Some(cmd) => cmd.into_argv("nfu.toml: build_command")?,
        };

        let mut inputs = InputsConfig::default();
        if let Some(p) = parsed.inputs.primary {
            inputs.primary = p;
        }
        if let Some(s) = parsed.inputs.stable {
            inputs.stable = if s.is_empty() { None } else { Some(s) };
        }

        let mut fallback = FallbackConfig::default();
        if let Some(b) = parsed.fallback.enable {
            fallback.enable = b;
        }
        if let Some(b) = parsed.fallback.prefer_binary_cache {
            fallback.prefer_binary_cache = b;
        }
        if let Some(b) = parsed.fallback.allow_stable {
            fallback.allow_stable = b;
        }
        if let Some(b) = parsed.fallback.allow_last_known_good {
            fallback.allow_last_known_good = b;
        }
        if let Some(b) = parsed.fallback.remote_cache_check {
            fallback.remote_cache_check = b;
        }
        if let Some(caches) = parsed.fallback.remote_caches {
            fallback.remote_caches = caches;
        }

        let mut packages = PackagesConfig::default();
        if let Some(m) = parsed.packages.mode {
            packages.mode = m;
        }
        if let Some(inc) = parsed.packages.include {
            packages.include = inc;
        }
        if let Some(exc) = parsed.packages.exclude {
            packages.exclude = exc;
        }
        if let Some(pol) = parsed.packages.policy {
            packages.policy = pol;
        }

        let raw_targets = parsed
            .targets
            .ok_or_else(|| NfuError::Config("nfu.toml: missing [targets.<name>] section".to_string()))?;
        let mut targets = BTreeMap::new();
        for (name, t) in raw_targets {
            targets.insert(
                name.clone(),
                TargetConfig {
                    name,
                    target_type: t.target_type,
                    attr: t.attr,
                    pkgs_attr: t.pkgs_attr,
                    checks: t.checks,
                },
            );
        }
        if targets.is_empty() {
            return Err(NfuError::Config(
                "nfu.toml: at least one target must be configured under [targets]".to_string(),
            ));
        }

        Ok(Self {
            version,
            lock_file,
            build_command,
            inputs,
            fallback,
            packages,
            targets,
        })
    }

    pub fn select_target(&self, requested: Option<&str>) -> Result<&TargetConfig> {
        match requested {
            Some(name) => self.targets.get(name).ok_or_else(|| {
                let avail: Vec<&str> = self.targets.keys().map(|s| s.as_str()).collect();
                NfuError::Config(format!(
                    "unknown target '{}' (configured targets: {})",
                    name,
                    avail.join(", ")
                ))
            }),
            None => {
                if self.targets.len() == 1 {
                    Ok(self.targets.values().next().unwrap())
                } else {
                    let avail: Vec<&str> = self.targets.keys().map(|s| s.as_str()).collect();
                    Err(NfuError::Config(format!(
                        "multiple targets configured ({}); pass --target <name>",
                        avail.join(", ")
                    )))
                }
            }
        }
    }

    pub fn is_multi_target(&self) -> bool {
        self.targets.len() > 1
    }

    pub fn fallback_policy(&self) -> EffectivePolicy {
        EffectivePolicy {
            from_nix_module: false,
            build_command: self.build_command.clone(),
            inputs: self.inputs.clone(),
            fallback: self.fallback.clone(),
            packages: self.packages.clone(),
        }
    }
}

fn deserialize_present_option<'de, T, D>(deserializer: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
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
            return Err(NfuError::Config(
                "programs.nfu._internal.spec must be a JSON object".to_string(),
            ));
        }
        let parsed: RawNixSpec = serde_json::from_value(spec.clone())
            .map_err(|e| NfuError::Config(format!("invalid programs.nfu._internal.spec: {}", e)))?;

        let build_command = match parsed.build_command {
            Some(cmd) => cmd.into_argv("programs.nfu.buildCommand")?,
            None => base.build_command.clone(),
        };

        let mut inputs = base.inputs.clone();
        if let Some(p) = parsed.inputs.primary {
            inputs.primary = p;
        }
        if let Some(stable_opt) = parsed.inputs.stable {
            inputs.stable = stable_opt.filter(|s| !s.is_empty());
        }

        let mut fallback = base.fallback.clone();
        if let Some(b) = parsed.fallback.enable {
            fallback.enable = b;
        }
        if let Some(b) = parsed.fallback.prefer_binary_cache {
            fallback.prefer_binary_cache = b;
        }
        if let Some(b) = parsed.fallback.allow_stable {
            fallback.allow_stable = b;
        }
        if let Some(b) = parsed.fallback.allow_last_known_good {
            fallback.allow_last_known_good = b;
        }
        if let Some(b) = parsed.fallback.remote_cache_check {
            fallback.remote_cache_check = b;
        }
        if let Some(caches) = parsed.fallback.remote_caches {
            fallback.remote_caches = caches;
        }

        let mut packages = PackagesConfig::default();
        if let Some(m) = parsed.packages.mode {
            packages.mode = m;
        }
        if let Some(inc) = parsed.packages.include {
            packages.include = inc;
        }
        if let Some(exc) = parsed.packages.exclude {
            packages.exclude = exc;
        }
        if let Some(pol) = parsed.packages.policy {
            packages.policy = pol;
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

pub fn parse_managed_packages(val: &Value) -> Result<Vec<ManagedPackage>> {
    let raw: Vec<RawManagedPackage> = serde_json::from_value(val.clone())
        .map_err(|e| NfuError::Config(format!("invalid discovered packages payload: {}", e)))?;
    Ok(raw
        .into_iter()
        .map(|p| {
            let check_attr = p.check_attr.unwrap_or_else(|| p.attr.clone());
            ManagedPackage {
                attr: p.attr,
                check_attr,
                allow_local_build: p.allow_local_build,
                eval_ok: p.eval_ok,
                drv_path: p.drv_path,
                version: p.version,
            }
        })
        .collect())
}

fn expand_binary_shorthand(bin: &str) -> Vec<String> {
    vec![
        bin.to_string(),
        "build".to_string(),
        "--no-link".to_string(),
        "--no-update-lock-file".to_string(),
        "{target}".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nfu_toml_structure() {
        let src = r#"
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"
stable = "nixpkgs-stable"

[targets."erik@lambda"]
type = "home-manager"
attr = "homeConfigurations.\"erik@lambda\""
checks = true

[packages]
mode = "explicit"
include = [
  "qutebrowser",
  "codex",
]

[packages.policy.codex]
allow_local_build = true
"#;
        let cfg = RepoConfig::parse_toml(src).expect("valid nfu.toml");
        assert_eq!(cfg.version, 1);
        assert!(cfg.targets.contains_key("erik@lambda"));
        assert_eq!(cfg.targets["erik@lambda"].target_type, TargetType::HomeManager);
        assert_eq!(cfg.packages.include.len(), 2);
        assert_eq!(cfg.packages.policy["codex"].allow_local_build, Some(true));
    }

    #[test]
    fn nix_spec_overrides_null_stable_and_build_command() {
        let base = RepoConfig::parse_toml(
            r#"
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#,
        )
        .unwrap();
        let spec = serde_json::json!({
            "buildCommand": "nom",
            "inputs": { "primary": "nixpkgs", "stable": null },
            "fallback": { "remoteCacheCheck": true, "remoteCaches": ["https://cache.nixos.org"] },
            "packages": { "mode": "auto", "exclude": ["fish"] }
        });
        let pol = EffectivePolicy::from_nix_spec(&spec, &base).unwrap();
        assert!(pol.from_nix_module);
        assert_eq!(pol.inputs.stable, None);
        assert_eq!(
            pol.build_command.as_deref(),
            Some(&[
                "nom".to_string(),
                "build".to_string(),
                "--no-link".to_string(),
                "--no-update-lock-file".to_string(),
                "{target}".to_string(),
            ][..])
        );
        assert!(pol.fallback.remote_cache_check);
        assert_eq!(pol.packages.mode, PackageMode::Auto);
        assert_eq!(pol.packages.exclude, vec!["fish".to_string()]);
    }
}
