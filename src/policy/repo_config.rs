use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::effective_policy::EffectivePolicy;
use super::target::{TargetConfig, TargetType};
use super::{FallbackStep, PolicyError, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InputsConfig {
    pub(crate) primary: String,
    pub(crate) secondary: Option<String>,
}

impl Default for InputsConfig {
    fn default() -> Self {
        Self {
            primary: "nixpkgs".to_string(),
            secondary: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FallbackConfig {
    pub(crate) enable: bool,
    pub(crate) order: Option<Vec<FallbackStep>>,
}

impl Default for FallbackConfig {
    fn default() -> Self {
        Self {
            enable: true,
            order: None,
        }
    }
}

impl FallbackConfig {
    pub(crate) fn steps(&self, has_secondary: bool) -> Vec<FallbackStep> {
        if !self.enable {
            return vec![FallbackStep::Primary];
        }
        if let Some(order) = &self.order {
            return order.clone();
        }
        if has_secondary {
            vec![
                FallbackStep::Primary,
                FallbackStep::LastKnownGood,
                FallbackStep::Secondary,
            ]
        } else {
            vec![FallbackStep::Primary, FallbackStep::LastKnownGood]
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PackageMode {
    #[default]
    Explicit,
    Auto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackagePolicyOverride {
    #[serde(default, alias = "allowLocalBuild")]
    pub(crate) allow_local_build: Option<bool>,
    #[serde(default, alias = "checkAttr")]
    pub(crate) check_attr: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PackagesConfig {
    pub(crate) mode: PackageMode,
    pub(crate) include: Vec<String>,
    pub(crate) exclude: Vec<String>,
    pub(crate) policy: BTreeMap<String, PackagePolicyOverride>,
}

#[derive(Debug, Clone)]
pub(crate) struct RepoConfig {
    pub(super) explicit: Vec<&'static str>,
    pub(crate) lock_file: String,
    pub(crate) build_command: Option<Vec<String>>,
    pub(crate) inputs: InputsConfig,
    pub(crate) fallback: FallbackConfig,
    pub(crate) packages: PackagesConfig,
    pub(crate) targets: BTreeMap<String, TargetConfig>,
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
                if argv.first().is_none_or(|bin| bin.trim().is_empty()) {
                    return Err(PolicyError::Invalid(format!(
                        "{field_name} list must contain a non-empty executable"
                    )));
                }
                for arg in argv.iter().skip(1).take_while(|arg| *arg != "--") {
                    let flag = arg.split('=').next().unwrap_or_default();
                    if matches!(
                        flag,
                        "--update-input"
                            | "--override-input"
                            | "--override-flake"
                            | "--recreate-lock-file"
                            | "--reference-lock-file"
                            | "--output-lock-file"
                            | "--write-lock-file"
                            | "--commit-lock-file"
                    ) {
                        return Err(PolicyError::Invalid(format!(
                            "{field_name} cannot change locked inputs using '{arg}'"
                        )));
                    }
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
}

impl RawFallback {
    pub(super) fn apply_to(
        self,
        target: &mut FallbackConfig,
        source: &str,
        explicit: &mut Vec<&'static str>,
    ) -> Result<()> {
        if let Some(order) = self.order {
            target.order = Some(super::order::parse_order(&order, source)?);
            explicit.push("order");
        }
        if let Some(enable) = self.enable {
            target.enable = enable;
            explicit.push("enable");
        }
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

pub(super) fn parse_secondary(value: String) -> Result<Option<String>> {
    if value.is_empty() {
        return Ok(None);
    }
    if value.trim().is_empty() {
        return Err(PolicyError::Invalid(
            "inputs.secondary cannot contain only whitespace".into(),
        ));
    }
    Ok(Some(value))
}

const fn default_true() -> bool {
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
    version: Option<u32>,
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
            Component::CurDir => {}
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

impl FromStr for RepoConfig {
    type Err = PolicyError;

    fn from_str(raw: &str) -> Result<Self> {
        Self::parse_toml(raw)
    }
}

impl RepoConfig {
    pub(crate) fn parse_toml(raw: &str) -> Result<Self> {
        let parsed: RawRepoConfig = toml::from_str(raw)?;
        let version = parsed.version.unwrap_or(1);
        if version != 1 {
            return Err(PolicyError::Invalid(format!(
                "nfu.toml: unsupported version {version} (expected 1)"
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
            inputs.secondary = parse_secondary(secondary)?;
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
            if name.trim().is_empty() {
                return Err(PolicyError::Invalid(
                    "nfu.toml: target names cannot be empty".into(),
                ));
            }
            if target.attr.trim().is_empty()
                || target
                    .pkgs_attr
                    .as_ref()
                    .is_some_and(|attr| attr.trim().is_empty())
            {
                return Err(PolicyError::Invalid(format!(
                    "nfu.toml: targets.{name} attr and pkgs_attr must be non-blank when set"
                )));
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

    pub(crate) fn select_target(&self, requested: Option<&str>) -> Result<&TargetConfig> {
        match requested {
            Some(name) => self.targets.get(name).ok_or_else(|| {
                let available: Vec<&str> = self.targets.keys().map(String::as_str).collect();
                PolicyError::Invalid(format!(
                    "unknown target '{name}' (configured targets: {})",
                    available.join(", ")
                ))
            }),
            None => {
                let mut values = self.targets.values();
                match (values.next(), values.next()) {
                    (Some(only), None) => Ok(only),
                    _ => {
                        let available: Vec<&str> =
                            self.targets.keys().map(String::as_str).collect();
                        Err(PolicyError::Invalid(format!(
                            "multiple targets configured ({}); pass --target <name>",
                            available.join(", ")
                        )))
                    }
                }
            }
        }
    }

    pub(crate) fn is_multi_target(&self) -> bool {
        self.targets.len() > 1
    }

    pub(crate) fn fallback_policy(&self) -> EffectivePolicy {
        EffectivePolicy {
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
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#
            );
            assert_eq!(source.parse::<RepoConfig>().unwrap().inputs.secondary, None);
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
order = ["primary", "last_known_good"]

[targets."user@host"]
type = "home-manager"
attr = "homeConfigurations.\"user@host\""
checks = true

[packages]
mode = "explicit"
include = ["qutebrowser", "chromium"]

[packages.policy.chromium]
allow_local_build = true
"#;
        let config = RepoConfig::parse_toml(source).expect("valid nfu.toml");
        assert!(config.targets.contains_key("user@host"));
        assert_eq!(
            config.targets["user@host"].target_type,
            TargetType::HomeManager
        );
        assert!(!config.fallback.enable);
        assert_eq!(
            config.fallback.order,
            Some(vec![FallbackStep::Primary, FallbackStep::LastKnownGood])
        );
        assert_eq!(config.packages.include.len(), 2);
        assert_eq!(
            config.packages.policy["chromium"].allow_local_build,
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
[targets.host]
type = "nixos"
attr = "nixosConfigurations.host"
"#
            ))
            .expect_err("empty primary must fail");
            assert!(err.to_string().contains("inputs.primary cannot be empty"));
        }
    }

    #[test]
    fn lock_file_validator_never_panics_and_blocks_traversal_and_reserved_paths() {
        for forbidden in [
            "",
            "/",
            "/etc/passwd",
            "../nfu.lock",
            "a/../b",
            ".git/config",
            ".GIT/HEAD",
            "flake.lock",
            "FLAKE.NIX",
            "nfu.toml",
            ":(top)nfu.lock",
            "locks/*.lock",
            "locks/",
            "locks/.",
            "a\0b",
        ] {
            assert!(
                validate_lock_file(forbidden).is_err(),
                "expected rejection for {forbidden:?}"
            );
        }
        assert_eq!(
            validate_lock_file("./locks/nfu.lock").expect("valid relative lock"),
            "locks/nfu.lock"
        );
    }
}
