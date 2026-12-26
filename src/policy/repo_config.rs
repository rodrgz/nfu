use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::effective_policy::EffectivePolicy;
use super::{FallbackStep, PolicyError, Result};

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
    pub secondary: Option<String>,
}

impl Default for InputsConfig {
    fn default() -> Self {
        Self {
            primary: "nixpkgs".to_string(),
            secondary: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FallbackConfig {
    pub order: Option<Vec<FallbackStep>>,
    pub enable: bool,
    pub prefer_binary_cache: bool,
    pub prefer_secondary_over_last_known_good: bool,
    pub allow_secondary: bool,
    pub allow_last_known_good: bool,
    pub remote_cache_check: bool,
    pub remote_caches: Vec<String>,
}

impl Default for FallbackConfig {
    fn default() -> Self {
        Self {
            enable: true,
            order: None,
            prefer_binary_cache: true,
            prefer_secondary_over_last_known_good: false,
            allow_secondary: true,
            allow_last_known_good: true,
            remote_cache_check: false,
            remote_caches: Vec::new(),
        }
    }
}

impl FallbackConfig {
    pub fn steps(&self) -> Vec<FallbackStep> {
        use FallbackStep::*;
        if !self.enable {
            return vec![Primary];
        }
        let mut steps = self.order.clone().unwrap_or_else(|| {
            if self.prefer_secondary_over_last_known_good {
                vec![Primary, Secondary, LastKnownGood]
            } else {
                vec![Primary, LastKnownGood, Secondary]
            }
        });
        steps.retain(|step| match step {
            Secondary => self.allow_secondary,
            LastKnownGood => self.allow_last_known_good,
            _ => true,
        });
        steps
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PackageMode {
    #[default]
    Explicit,
    Auto,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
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
    pub(super) explicit: Vec<&'static str>,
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
#[serde(deny_unknown_fields)]
struct RawTomlInputs {
    primary: Option<String>,
    secondary: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawFallback {
    order: Option<Vec<String>>,
    enable: Option<bool>,
    #[serde(alias = "preferBinaryCache")]
    prefer_binary_cache: Option<bool>,
    #[serde(alias = "preferSecondaryOverLastKnownGood")]
    prefer_secondary_over_last_known_good: Option<bool>,
    #[serde(alias = "allowSecondary")]
    allow_secondary: Option<bool>,
    #[serde(alias = "allowLastKnownGood")]
    allow_last_known_good: Option<bool>,
    #[serde(alias = "remoteCacheCheck")]
    remote_cache_check: Option<bool>,
    #[serde(alias = "remoteCaches")]
    remote_caches: Option<Vec<String>>,
}

impl RawFallback {
    pub(super) fn apply_to(
        self,
        target: &mut FallbackConfig,
        source: &str,
        explicit: &mut Vec<&'static str>,
    ) -> Result<()> {
        let legacy = [
            ("prefer_binary_cache", self.prefer_binary_cache.is_some()),
            (
                "prefer_secondary_over_last_known_good",
                self.prefer_secondary_over_last_known_good.is_some(),
            ),
            ("allow_secondary", self.allow_secondary.is_some()),
            (
                "allow_last_known_good",
                self.allow_last_known_good.is_some(),
            ),
            ("remote_cache_check", self.remote_cache_check.is_some()),
            ("remote_caches", self.remote_caches.is_some()),
        ];
        let conflicts: Vec<_> = legacy
            .into_iter()
            .filter_map(|(key, present)| present.then_some(key))
            .collect();
        if let Some(order) = self.order {
            if !conflicts.is_empty() {
                return Err(PolicyError::Invalid(format!(
                    "{source}.order conflicts with legacy options: {}. Remove these keys to migrate: order uses build to permit compilation and cache:<url> to search previous releases. Omit order to keep current-revision remote checks.",
                    conflicts.join(", ")
                )));
            }
            target.order = Some(super::order::parse_order(order, source)?);
            explicit.push("order");
        }
        if let Some(enable) = self.enable {
            target.enable = enable;
            explicit.push("enable");
        }
        // An ordered policy never inherits legacy probes or build permissions.
        // An explicit veto at either level still applies.
        if target.order.is_some() {
            target.prefer_binary_cache = true;
            target.prefer_secondary_over_last_known_good = false;
            target.remote_cache_check = false;
            target.remote_caches.clear();
            target.allow_secondary &= self.allow_secondary.unwrap_or(true);
            target.allow_last_known_good &= self.allow_last_known_good.unwrap_or(true);
        } else {
            target.prefer_binary_cache = self
                .prefer_binary_cache
                .unwrap_or(target.prefer_binary_cache);
            target.prefer_secondary_over_last_known_good = self
                .prefer_secondary_over_last_known_good
                .unwrap_or(target.prefer_secondary_over_last_known_good);
            target.allow_secondary = self.allow_secondary.unwrap_or(target.allow_secondary);
            target.allow_last_known_good = self
                .allow_last_known_good
                .unwrap_or(target.allow_last_known_good);
            target.remote_cache_check =
                self.remote_cache_check.unwrap_or(target.remote_cache_check);
            if let Some(caches) = self.remote_caches {
                target.remote_caches = caches;
            }
        }
        explicit.extend(conflicts);
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPackages {
    mode: Option<PackageMode>,
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    policy: Option<BTreeMap<String, PackagePolicyOverride>>,
}

impl RawPackages {
    pub(super) fn apply_to(self, target: &mut PackagesConfig, explicit: &mut Vec<&'static str>) {
        if let Some(mode) = self.mode {
            explicit.push("packages.mode");
            target.mode = mode;
        }
        if let Some(include) = self.include {
            explicit.push("packages.include");
            target.include = include;
        }
        if let Some(exclude) = self.exclude {
            explicit.push("packages.exclude");
            target.exclude = exclude;
        }
        if let Some(policy) = self.policy {
            explicit.push("packages.policy");
            target.policy = policy;
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTomlTarget {
    #[serde(rename = "type")]
    target_type: TargetType,
    attr: String,
    pkgs_attr: Option<String>,
    #[serde(default = "default_true")]
    checks: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepoConfig {
    version: Option<i64>,
    lock_file: Option<String>,
    build_command: Option<RawBuildCommand>,
    #[serde(default)]
    inputs: RawTomlInputs,
    #[serde(default)]
    fallback: RawFallback,
    #[serde(default)]
    packages: RawPackages,
    targets: Option<BTreeMap<String, RawTomlTarget>>,
}

fn validate_lock_file(raw: &str) -> Result<String> {
    use std::path::{Component, Path, PathBuf};

    let path = Path::new(raw);
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(name) if !name.eq_ignore_ascii_case(".git") => normalized.push(name),
            _ => {
                return Err(PolicyError::Invalid(format!(
                    "lock_file must stay inside the repository: {raw:?}"
                )));
            }
        }
    }
    let name = normalized.to_string_lossy();
    if name.is_empty()
        || raw.ends_with('/')
        || raw.ends_with("/.")
        || name.starts_with(':')
        || name.contains(['\0', '*', '?', '['])
    {
        return Err(PolicyError::Invalid(
            "lock_file must name a file without Git pathspecs".into(),
        ));
    }
    if ["flake.lock", "flake.nix", "nfu.toml"]
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
    {
        return Err(PolicyError::Invalid(format!(
            "lock_file cannot overwrite {name}"
        )));
    }
    Ok(name.into_owned())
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

        let lock_file = validate_lock_file(parsed.lock_file.as_deref().unwrap_or("nfu.lock"))?;
        let mut explicit = Vec::new();
        if parsed.build_command.is_some() {
            explicit.push("build_command");
        }
        let build_command = match parsed.build_command {
            None => None,
            Some(command) => command.into_argv("nfu.toml: build_command")?,
        };

        let mut inputs = InputsConfig::default();
        if let Some(primary) = parsed.inputs.primary {
            if primary.trim().is_empty() {
                return Err(PolicyError::Invalid(
                    "nfu.toml: inputs.primary cannot be empty".to_string(),
                ));
            }
            explicit.push("inputs.primary");
            inputs.primary = primary;
        }
        if let Some(secondary) = parsed.inputs.secondary {
            explicit.push("inputs.secondary");
            inputs.secondary = if secondary.is_empty() {
                None
            } else {
                Some(secondary)
            };
        }

        let mut fallback = FallbackConfig::default();
        parsed
            .fallback
            .apply_to(&mut fallback, "nfu.toml: fallback", &mut explicit)?;

        let mut packages = PackagesConfig::default();
        parsed.packages.apply_to(&mut packages, &mut explicit);

        let raw_targets = parsed.targets.ok_or_else(|| {
            PolicyError::Invalid("nfu.toml: missing [targets.<name>] section".to_string())
        })?;
        let mut targets = BTreeMap::new();
        for (name, target) in raw_targets {
            if name.is_empty() {
                return Err(PolicyError::Invalid(
                    "nfu.toml: target names cannot be empty".into(),
                ));
            }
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
            explicit,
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
            merged_discovery: false,
            diagnostics: self.diagnostics(&[], &self.inputs, &self.fallback),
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
    fn missing_and_empty_secondary_disable_the_input() {
        for secondary in ["", r#"secondary = """#, r#"# secondary = "nixpkgs-stable""#] {
            let source = format!(
                r#"[inputs]
{secondary}
[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
"#
            );
            assert_eq!(
                RepoConfig::parse_toml(&source).unwrap().inputs.secondary,
                None
            );
        }
    }

    #[test]
    fn parses_nfu_toml_structure() {
        let source = r#"
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"
secondary = "nixpkgs-stable"

[fallback]
enable = false
prefer_binary_cache = false
allow_secondary = false
allow_last_known_good = false
remote_cache_check = true
remote_caches = ["https://cache.nixos.org"]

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
        assert!(!config.fallback.enable);
        assert!(!config.fallback.prefer_binary_cache);
        assert!(!config.fallback.allow_secondary);
        assert!(!config.fallback.allow_last_known_good);
        assert!(config.fallback.remote_cache_check);
        assert_eq!(
            config.fallback.remote_caches,
            vec!["https://cache.nixos.org".to_string()]
        );
        assert_eq!(config.packages.include.len(), 2);
        assert_eq!(
            config.packages.policy["codex"].allow_local_build,
            Some(true)
        );
    }

    #[test]
    fn rejects_empty_primary_input() {
        for primary in ["", "   "] {
            let err = RepoConfig::parse_toml(&format!(
                r#"
[inputs]
primary = "{primary}"
[targets.lambda]
type = "nixos"
attr = "nixosConfigurations.lambda"
"#
            ))
            .expect_err("empty primary must fail");
            assert!(err.to_string().contains("inputs.primary cannot be empty"));
        }
    }
}
