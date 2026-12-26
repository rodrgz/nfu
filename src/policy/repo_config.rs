use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::effective_policy::EffectivePolicy;
use super::{PolicyError, Result};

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
        if let Some(pkgs_attr) = custom_pkgs_attr {
            return Some(format!(".#{}", pkgs_attr));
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
            PolicyError::Invalid(format!(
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

impl FromStr for PackageMode {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "explicit" => Ok(Self::Explicit),
            "auto" => Ok(Self::Auto),
            other => Err(format!(
                "invalid package mode '{}'; expected explicit or auto",
                other
            )),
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
    pub lock_file: String,
    pub build_command: Option<Vec<String>>,
    pub inputs: InputsConfig,
    pub fallback: FallbackConfig,
    pub packages: PackagesConfig,
    pub targets: BTreeMap<String, TargetConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawBuildCommand {
    Shorthand(String),
    Argv(Vec<String>),
}

impl RawBuildCommand {
    pub(crate) fn into_argv(self, field_name: &str) -> Result<Option<Vec<String>>> {
        match self {
            Self::Shorthand(value) => {
                if value.trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(expand_binary_shorthand(value.trim())))
                }
            }
            Self::Argv(argv) => {
                if argv.is_empty() || argv[0].trim().is_empty() {
                    return Err(PolicyError::Invalid(format!(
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
    pub fn parse_toml(raw: &str) -> Result<Self> {
        let parsed: RawRepoConfig = toml::from_str(raw)?;
        let version = parsed.version.unwrap_or(1);
        if version != 1 {
            return Err(PolicyError::Invalid(format!(
                "nfu.toml: unsupported version {} (expected 1)",
                version
            )));
        }

        let lock_file = parsed.lock_file.unwrap_or_else(|| "nfu.lock".to_string());
        let build_command = match parsed.build_command {
            None => None,
            Some(command) => command.into_argv("nfu.toml: build_command")?,
        };

        let mut inputs = InputsConfig::default();
        if let Some(primary) = parsed.inputs.primary {
            inputs.primary = primary;
        }
        if let Some(stable) = parsed.inputs.stable {
            inputs.stable = if stable.is_empty() {
                None
            } else {
                Some(stable)
            };
        }

        let mut fallback = FallbackConfig::default();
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
        if let Some(value) = parsed.fallback.remote_caches {
            fallback.remote_caches = value;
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

        let raw_targets = parsed.targets.ok_or_else(|| {
            PolicyError::Invalid("nfu.toml: missing [targets.<name>] section".to_string())
        })?;
        let mut targets = BTreeMap::new();
        for (name, target) in raw_targets {
            targets.insert(
                name.clone(),
                TargetConfig {
                    name,
                    target_type: target.target_type,
                    attr: target.attr,
                    pkgs_attr: target.pkgs_attr,
                    checks: target.checks,
                },
            );
        }
        if targets.is_empty() {
            return Err(PolicyError::Invalid(
                "nfu.toml: at least one target must be configured under [targets]".to_string(),
            ));
        }

        Ok(Self {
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
                let available: Vec<&str> = self.targets.keys().map(String::as_str).collect();
                PolicyError::Invalid(format!(
                    "unknown target '{}' (configured targets: {})",
                    name,
                    available.join(", ")
                ))
            }),
            None => {
                if self.targets.len() == 1 {
                    Ok(self.targets.values().next().expect("one target exists"))
                } else {
                    let available: Vec<&str> = self.targets.keys().map(String::as_str).collect();
                    Err(PolicyError::Invalid(format!(
                        "multiple targets configured ({}); pass --target <name>",
                        available.join(", ")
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

pub(crate) fn expand_binary_shorthand(bin: &str) -> Vec<String> {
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
        let source = r#"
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
include = ["qutebrowser", "codex"]

[packages.policy.codex]
allow_local_build = true
"#;
        let config = RepoConfig::parse_toml(source).expect("valid nfu.toml");
        assert!(config.targets.contains_key("erik@lambda"));
        assert_eq!(
            config.targets["erik@lambda"].target_type,
            TargetType::HomeManager
        );
        assert_eq!(config.packages.include.len(), 2);
        assert_eq!(
            config.packages.policy["codex"].allow_local_build,
            Some(true)
        );
    }
}
