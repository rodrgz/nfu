use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::target::{TargetConfig, TargetType};
use super::{CacheUrl, FallbackOrder, FallbackStep, PolicyError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FallbackConfig {
    pub(crate) enable: bool,
    pub(crate) order: Option<FallbackOrder>,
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
    /// What to try after primary.
    pub(crate) fn steps(&self, has_secondary: bool) -> Vec<FallbackStep> {
        if !self.enable {
            return Vec::new();
        }
        if let Some(order) = &self.order {
            return order.steps().to_vec();
        }
        let mut steps = vec![
            FallbackStep::Cache(CacheUrl::nixos_org()),
            FallbackStep::LastKnownGood,
        ];
        if has_secondary {
            steps.push(FallbackStep::Secondary);
        }
        steps
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PackageMode {
    #[default]
    Explicit,
    Auto,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackagePolicyOverride {
    pub(crate) allow_local_build: Option<bool>,
    pub(crate) check_attr: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackagesConfig {
    pub(crate) mode: PackageMode,
    pub(crate) include: Vec<String>,
    pub(crate) exclude: Vec<String>,
    pub(crate) policy: BTreeMap<String, PackagePolicyOverride>,
}

/// The policy that the entry of a target in `nfu.targets` holds. It applies when
/// the target does not enable the module. A key that the entry leaves out has the
/// default of the module option.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EntryPolicy {
    /// The policy keys that the entry sets.
    pub(crate) keys: Vec<&'static str>,
    pub(crate) build_command: Option<Vec<String>>,
    pub(crate) inputs: InputsConfig,
    pub(crate) fallback: FallbackConfig,
    pub(crate) packages: PackagesConfig,
}

/// What the `nfu` output of the flake holds.
#[derive(Debug, Clone)]
pub(crate) struct RepoConfig {
    pub(crate) targets: BTreeMap<String, TargetConfig>,
}

const POLICY_KEYS: [&str; 4] = ["inputs", "fallback", "packages", "buildCommand"];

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

/// `setting` names the value in the error.
pub(super) fn parse_primary(value: String, setting: &str) -> Result<String> {
    if value.trim().is_empty() {
        return Err(PolicyError::Invalid(format!("{setting} cannot be empty")));
    }
    Ok(value)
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

fn invalid(message: String) -> PolicyError {
    PolicyError::Invalid(message)
}

/// `name` as a component of the attribute path in an error.
fn quoted(name: &str) -> String {
    let identifier = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '-'));
    if identifier {
        name.to_string()
    } else {
        Value::from(name).to_string()
    }
}

// No message of this parser quotes a value: a cache URL can hold a password.

/// The attribute set at `at`, which may hold the keys in `known` only.
fn attrs(at: &str, value: Value, known: &[&str]) -> Result<Map<String, Value>> {
    let Value::Object(fields) = value else {
        return Err(invalid(format!("{at} must be an attribute set")));
    };
    if let Some(key) = fields.keys().find(|key| !known.contains(&key.as_str())) {
        let hint = if key == "type" {
            "the kind of a target comes from its attr, so remove type".to_string()
        } else {
            format!("{at} takes {}", known.join(", "))
        };
        return Err(invalid(format!("unknown key {at}.{}: {hint}", quoted(key))));
    }
    Ok(fields)
}

fn string(at: &str, value: Value) -> Result<String> {
    match value {
        Value::String(value) => Ok(value),
        _ => Err(invalid(format!("{at} must be a string"))),
    }
}

fn boolean(at: &str, value: &Value) -> Result<bool> {
    value
        .as_bool()
        .ok_or_else(|| invalid(format!("{at} must be true or false")))
}

fn strings(at: &str, value: Value) -> Result<Vec<String>> {
    let error = || invalid(format!("{at} must be a list of strings"));
    let Value::Array(values) = value else {
        return Err(error());
    };
    values
        .into_iter()
        .map(|value| match value {
            Value::String(value) => Ok(value),
            _ => Err(error()),
        })
        .collect()
}

fn parse_inputs(at: &str, value: Value) -> Result<InputsConfig> {
    let mut fields = attrs(at, value, &["primary", "secondary"])?;
    let mut inputs = InputsConfig::default();
    if let Some(primary) = fields.remove("primary") {
        let at = format!("{at}.primary");
        inputs.primary = parse_primary(string(&at, primary)?, &at)?;
    }
    if let Some(secondary) = fields.remove("secondary").filter(|value| !value.is_null()) {
        inputs.secondary = parse_secondary(string(&format!("{at}.secondary"), secondary)?)?;
    }
    Ok(inputs)
}

fn parse_fallback(at: &str, value: Value) -> Result<FallbackConfig> {
    let mut fields = attrs(at, value, &["enable", "order"])?;
    let mut fallback = FallbackConfig::default();
    if let Some(enable) = fields.remove("enable") {
        fallback.enable = boolean(&format!("{at}.enable"), &enable)?;
    }
    if let Some(order) = fields.remove("order").filter(|value| !value.is_null()) {
        let order = strings(&format!("{at}.order"), order)?;
        fallback.order = Some(FallbackOrder::parse(&order, at)?);
    }
    Ok(fallback)
}

fn parse_package_policy(at: &str, value: Value) -> Result<PackagePolicyOverride> {
    let mut fields = attrs(at, value, &["allowLocalBuild", "checkAttr"])?;
    let mut policy = PackagePolicyOverride::default();
    if let Some(allow) = fields
        .remove("allowLocalBuild")
        .filter(|value| !value.is_null())
    {
        policy.allow_local_build = Some(boolean(&format!("{at}.allowLocalBuild"), &allow)?);
    }
    if let Some(check) = fields.remove("checkAttr").filter(|value| !value.is_null()) {
        policy.check_attr = Some(string(&format!("{at}.checkAttr"), check)?);
    }
    Ok(policy)
}

fn parse_packages(at: &str, value: Value) -> Result<PackagesConfig> {
    let mut fields = attrs(at, value, &["mode", "include", "exclude", "policy"])?;
    let mut packages = PackagesConfig::default();
    if let Some(mode) = fields.remove("mode") {
        packages.mode = match mode.as_str() {
            Some("explicit") => PackageMode::Explicit,
            Some("auto") => PackageMode::Auto,
            _ => {
                return Err(invalid(format!(
                    "{at}.mode must be \"explicit\" or \"auto\""
                )));
            }
        };
    }
    if let Some(include) = fields.remove("include") {
        packages.include = strings(&format!("{at}.include"), include)?;
    }
    if let Some(exclude) = fields.remove("exclude") {
        packages.exclude = strings(&format!("{at}.exclude"), exclude)?;
    }
    if let Some(policy) = fields.remove("policy") {
        let at = format!("{at}.policy");
        let Value::Object(entries) = policy else {
            return Err(invalid(format!("{at} must be an attribute set")));
        };
        for (name, entry) in entries {
            let entry = parse_package_policy(&format!("{at}.{}", quoted(&name)), entry)?;
            packages.policy.insert(name, entry);
        }
    }
    Ok(packages)
}

fn parse_target(name: &str, value: Value) -> Result<TargetConfig> {
    if name.trim().is_empty() {
        return Err(invalid("nfu.targets: target names cannot be empty".into()));
    }
    let at = format!("nfu.targets.{}", quoted(name));
    let known = [
        "attr",
        "pkgsAttr",
        "checks",
        "inputs",
        "fallback",
        "packages",
        "buildCommand",
    ];
    let mut fields = attrs(&at, value, &known)?;

    let attr = fields
        .remove("attr")
        .ok_or_else(|| invalid(format!("{at}.attr is required")))?;
    let attr = string(&format!("{at}.attr"), attr)?;
    if attr.trim().is_empty() {
        return Err(invalid(format!("{at}.attr cannot be blank")));
    }
    let target_type = TargetType::of_attr(&attr)
        .ok_or_else(|| invalid(format!("{at}.attr has a quote that is not closed")))?;

    let pkgs_attr = fields
        .remove("pkgsAttr")
        .filter(|value| !value.is_null())
        .map(|value| string(&format!("{at}.pkgsAttr"), value))
        .transpose()?;
    if pkgs_attr
        .as_ref()
        .is_some_and(|attr| attr.trim().is_empty())
    {
        return Err(invalid(format!("{at}.pkgsAttr cannot be blank")));
    }
    // A host that does not evaluate must not block building the others, and
    // `nix flake check` evaluates all of them.
    let checks = match fields.remove("checks") {
        Some(value) => boolean(&format!("{at}.checks"), &value)?,
        None => target_type == TargetType::FlakeAttr,
    };

    let mut entry = EntryPolicy {
        keys: POLICY_KEYS
            .into_iter()
            .filter(|key| fields.contains_key(*key))
            .collect(),
        ..EntryPolicy::default()
    };
    if let Some(inputs) = fields.remove("inputs") {
        entry.inputs = parse_inputs(&format!("{at}.inputs"), inputs)?;
    }
    if let Some(fallback) = fields.remove("fallback") {
        entry.fallback = parse_fallback(&format!("{at}.fallback"), fallback)?;
    }
    if let Some(packages) = fields.remove("packages") {
        entry.packages = parse_packages(&format!("{at}.packages"), packages)?;
    }
    if let Some(command) = fields
        .remove("buildCommand")
        .filter(|value| !value.is_null())
    {
        let at = format!("{at}.buildCommand");
        let command = match command {
            Value::String(command) => RawBuildCommand::Shorthand(command),
            command => RawBuildCommand::Argv(strings(&at, command)?),
        };
        entry.build_command = command.into_argv(&at)?;
    }

    Ok(TargetConfig {
        name: name.to_string(),
        target_type,
        attr,
        pkgs_attr,
        checks,
        entry,
    })
}

fn parse_output(output: Value) -> Result<RepoConfig> {
    let Value::Object(mut output) = output else {
        return Err(invalid(
            "the `nfu` output of flake.nix must be an attribute set, as in `nfu.targets = nfu.lib.hosts self;`".into(),
        ));
    };
    if let Some(key) = output.keys().find(|key| *key != "targets") {
        return Err(invalid(format!(
            "unknown key nfu.{}: the `nfu` output holds only targets. Policy belongs in programs.nfu, or in the target's entry under nfu.targets",
            quoted(key)
        )));
    }
    let targets = match output.remove("targets") {
        Some(Value::Object(targets)) if !targets.is_empty() => targets,
        Some(Value::Object(_)) | None => {
            return Err(invalid(
                "the `nfu` output of flake.nix has no target; add one, as in `nfu.targets = nfu.lib.hosts self;`".into(),
            ));
        }
        Some(_) => return Err(invalid("nfu.targets must be an attribute set".into())),
    };
    let targets = targets
        .into_iter()
        .map(|(name, value)| Ok((name.clone(), parse_target(&name, value)?)))
        .collect::<Result<_>>()?;
    Ok(RepoConfig { targets })
}

impl RepoConfig {
    /// Reads the JSON of the `nfu` output.
    pub(crate) fn from_output(output: Value) -> Result<Self> {
        // A key or a name in a message could be a URL.
        parse_output(output)
            .map_err(|error| invalid(CacheUrl::nixos_org().redact_in(&error.to_string())))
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
    use serde_json::json;

    use super::*;

    const HOST: &str = "nixosConfigurations.host";

    fn parse(output: Value) -> Result<RepoConfig> {
        RepoConfig::from_output(output)
    }

    /// The target `host` with `entry`, plus an attr unless it has one.
    fn host(mut entry: Value) -> Result<TargetConfig> {
        if entry.get("attr").is_none() {
            entry["attr"] = HOST.into();
        }
        Ok(parse(json!({"targets": {"host": entry}}))?
            .targets
            .remove("host")
            .unwrap())
    }

    fn error(output: Value) -> String {
        parse(output).expect_err("invalid output").to_string()
    }

    #[test]
    fn an_entry_without_policy_keys_has_the_defaults_of_the_module() {
        let target = host(json!({})).unwrap();
        assert!(target.entry.keys.is_empty());
        assert_eq!(target.entry.inputs.primary, "nixpkgs");
        assert_eq!(target.entry.inputs.secondary, None);
        assert!(target.entry.fallback.enable);
        assert_eq!(target.entry.fallback.order, None);
        assert_eq!(target.entry.packages.mode, PackageMode::Explicit);
        assert!(target.entry.packages.include.is_empty());
        assert_eq!(target.entry.build_command, None);
        assert_eq!(target.pkgs_attr, None);
    }

    #[test]
    fn an_entry_can_be_partial_at_every_level() {
        let target = host(json!({
            "pkgsAttr": "legacyPackages.x86_64-linux",
            "inputs": {"secondary": "stable"},
            "fallback": {"order": ["primary", "last_known_good"]},
            "packages": {"include": ["chromium"], "policy": {"chromium": {"allowLocalBuild": true}}},
            "buildCommand": "nom",
        }))
        .unwrap();
        assert_eq!(
            target.entry.keys,
            ["inputs", "fallback", "packages", "buildCommand"]
        );
        assert_eq!(target.entry.inputs.primary, "nixpkgs");
        assert_eq!(target.entry.inputs.secondary.as_deref(), Some("stable"));
        assert!(target.entry.fallback.enable);
        assert_eq!(
            target.entry.fallback.order,
            Some(FallbackOrder::of(vec![FallbackStep::LastKnownGood]))
        );
        assert_eq!(target.entry.packages.mode, PackageMode::Explicit);
        let policy = &target.entry.packages.policy["chromium"];
        assert_eq!(policy.allow_local_build, Some(true));
        assert_eq!(policy.check_attr, None);
        assert_eq!(
            target.entry.build_command,
            Some(expand_binary_shorthand("nom"))
        );
        assert_eq!(
            target.pkgs_attr.as_deref(),
            Some("legacyPackages.x86_64-linux")
        );
        // Setting a key to nothing is still setting it.
        let target = host(json!({"inputs": {}, "buildCommand": null})).unwrap();
        assert_eq!(target.entry.keys, ["inputs", "buildCommand"]);
    }

    #[test]
    fn missing_and_empty_secondary_disable_the_input() {
        for inputs in [
            json!({}),
            json!({"secondary": ""}),
            json!({"secondary": null}),
        ] {
            assert_eq!(
                host(json!({"inputs": inputs}))
                    .unwrap()
                    .entry
                    .inputs
                    .secondary,
                None
            );
        }
    }

    #[test]
    fn the_kind_and_the_default_of_checks_come_from_the_attr() {
        use TargetType::*;
        for (attr, kind) in [
            ("nixosConfigurations.host", Nixos),
            ("darwinConfigurations.host", Darwin),
            ("homeConfigurations.host", HomeManager),
            (r#"homeConfigurations."user@host.lan""#, HomeManager),
            (
                "legacyPackages.x86_64-linux.homeConfigurations.me",
                HomeManager,
            ),
            (r#""nixosConfigurations".host"#, Nixos),
            ("packages.x86_64-linux.hello", FlakeAttr),
            (r#"packages."nixosConfigurations.host""#, FlakeAttr),
            ("nixosConfigurations", FlakeAttr),
            ("homeConfigurations.me.activationPackage", FlakeAttr),
        ] {
            let target = host(json!({"attr": attr})).unwrap();
            assert_eq!(target.target_type, kind, "{attr}");
            assert_eq!(target.attr, attr);
            assert_eq!(target.checks, kind == FlakeAttr, "{attr}");
            for checks in [true, false] {
                let target = host(json!({"attr": attr, "checks": checks})).unwrap();
                assert_eq!(target.checks, checks);
            }
        }
        let err = host(json!({"attr": r#"homeConfigurations."me"#})).unwrap_err();
        assert!(err.to_string().contains("not closed"), "{err}");
    }

    #[test]
    fn only_targets_are_allowed_and_at_least_one() {
        for output in [json!({}), json!({"targets": {}})] {
            let err = error(output);
            assert!(err.contains("nfu.targets = nfu.lib.hosts self;"), "{err}");
        }
        let err = error(json!({"targets": {"host": {"attr": HOST}}, "inputs": {}}));
        for part in ["nfu.inputs", "programs.nfu", "nfu.targets"] {
            assert!(err.contains(part), "{part}: {err}");
        }
        assert!(error(json!([])).contains("must be an attribute set"));
        assert!(error(json!({"targets": []})).contains("nfu.targets must be"));
    }

    #[test]
    fn unknown_keys_name_the_target_and_the_key() {
        for (entry, key) in [
            (json!({"type": "nixos"}), "nfu.targets.host.type"),
            (json!({"pkgs_attr": "x"}), "nfu.targets.host.pkgs_attr"),
            (
                json!({"build_command": "nom"}),
                "nfu.targets.host.build_command",
            ),
            (
                json!({"inputs": {"primay": "x"}}),
                "nfu.targets.host.inputs.primay",
            ),
            (
                json!({"fallback": {"remoteCaches": []}}),
                "nfu.targets.host.fallback.remoteCaches",
            ),
            (
                json!({"packages": {"includes": []}}),
                "nfu.targets.host.packages.includes",
            ),
            (
                json!({"packages": {"policy": {"a.b": {"allow_local_build": true}}}}),
                r#"nfu.targets.host.packages.policy."a.b".allow_local_build"#,
            ),
        ] {
            let err = host(entry).unwrap_err().to_string();
            assert!(err.contains(&format!("unknown key {key}:")), "{key}: {err}");
        }
        let err = error(json!({"targets": {"user@host.lan": {"atr": "x"}}}));
        assert!(err.contains(r#"nfu.targets."user@host.lan".atr"#), "{err}");
        let err = error(json!({"targets": {"host": {}}}));
        assert!(err.contains("nfu.targets.host.attr is required"), "{err}");
    }

    #[test]
    fn rejects_empty_primary_input_and_blank_attributes() {
        for primary in ["", "   "] {
            let err = host(json!({"inputs": {"primary": primary}})).unwrap_err();
            assert!(
                err.to_string()
                    .contains("nfu.targets.host.inputs.primary cannot be empty"),
                "{err}"
            );
        }
        for entry in [
            json!({"attr": " "}),
            json!({"pkgsAttr": ""}),
            json!({"inputs": {"secondary": "  "}}),
        ] {
            assert!(host(entry.clone()).is_err(), "{entry}");
        }
        assert!(parse(json!({"targets": {" ": {"attr": HOST}}})).is_err());
    }

    #[test]
    fn no_error_shows_the_secret_of_a_cache_url() {
        let url = "https://alice:MARKER@cache.invalid/?token=MARKER";
        let cache = format!("cache:{url}");
        for output in [
            json!(cache),
            json!({"targets": cache}),
            json!({"targets": {"host": cache}}),
            json!({"targets": {"host": {"attr": HOST}}, url: 1}),
            json!({"targets": {url: {}}}),
            json!({"targets": {"host": {"attr": HOST, url: 1}}}),
            json!({"targets": {"host": {"attr": HOST, "checks": cache}}}),
            json!({"targets": {"host": {"attr": HOST, "inputs": cache}}}),
            json!({"targets": {"host": {"attr": HOST, "fallback": cache}}}),
            json!({"targets": {"host": {"attr": HOST, "fallback": {"enable": cache}}}}),
            json!({"targets": {"host": {"attr": HOST, "fallback": {"order": cache}}}}),
            json!({"targets": {"host": {"attr": HOST, "fallback": {"order": [cache]}}}}),
            json!({"targets": {"host": {"attr": HOST, "fallback": {
                "order": ["primary", cache, cache]
            }}}}),
            json!({"targets": {"host": {"attr": HOST, "packages": {"mode": cache}}}}),
            json!({"targets": {"host": {"attr": HOST, "packages": {"include": cache}}}}),
            json!({"targets": {"host": {"attr": HOST, "buildCommand": {"url": cache}}}}),
        ] {
            let err = error(output.clone());
            assert!(!err.contains("MARKER"), "{output}: {err}");
        }
    }
}
