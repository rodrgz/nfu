use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::error::{NfuError, Result};
use crate::json::JsonValue;
use crate::toml_lite::{self, TomlValue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetType {
    Nixos,
    Darwin,
    HomeManager,
    FlakeAttr,
}

impl TargetType {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "nixos" => Ok(Self::Nixos),
            "darwin" => Ok(Self::Darwin),
            "home-manager" => Ok(Self::HomeManager),
            "flake-attr" => Ok(Self::FlakeAttr),
            other => Err(NfuError::Config(format!(
                "unsupported target type '{}' (expected nixos, darwin, home-manager, or flake-attr)",
                other
            ))),
        }
    }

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageMode {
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

#[derive(Debug, Clone, Default)]
pub struct PackagePolicyOverride {
    pub allow_local_build: Option<bool>,
    pub check_attr: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PackagesConfig {
    pub mode: PackageMode,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub policy: BTreeMap<String, PackagePolicyOverride>,
}

impl Default for PackagesConfig {
    fn default() -> Self {
        Self {
            mode: PackageMode::Explicit,
            include: Vec::new(),
            exclude: Vec::new(),
            policy: BTreeMap::new(),
        }
    }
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
        let root = toml_lite::parse(raw).map_err(NfuError::Config)?;
        let version = root.get("version").and_then(|v| v.as_i64()).unwrap_or(1);
        if version != 1 {
            return Err(NfuError::Config(format!(
                "nfu.toml: unsupported version {} (expected 1)",
                version
            )));
        }
        let lock_file = root
            .get("lock_file")
            .and_then(|v| v.as_str())
            .unwrap_or("nfu.lock")
            .to_string();
        let build_command = match root.get("build_command") {
            None => None,
            Some(val) => parse_toml_build_command(val)?,
        };

        let mut inputs = InputsConfig::default();
        if let Some(tbl) = root.get("inputs").and_then(|v| v.as_table()) {
            if let Some(p) = tbl.get("primary").and_then(|v| v.as_str()) {
                inputs.primary = p.to_string();
            }
            if let Some(s) = tbl.get("stable").and_then(|v| v.as_str()) {
                inputs.stable = if s.is_empty() {
                    None
                } else {
                    Some(s.to_string())
                };
            }
        }

        let mut fallback = FallbackConfig::default();
        if let Some(tbl) = root.get("fallback").and_then(|v| v.as_table()) {
            if let Some(b) = tbl.get("enable").and_then(|v| v.as_bool()) {
                fallback.enable = b;
            }
            if let Some(b) = tbl.get("prefer_binary_cache").and_then(|v| v.as_bool()) {
                fallback.prefer_binary_cache = b;
            }
            if let Some(b) = tbl.get("allow_stable").and_then(|v| v.as_bool()) {
                fallback.allow_stable = b;
            }
            if let Some(b) = tbl.get("allow_last_known_good").and_then(|v| v.as_bool()) {
                fallback.allow_last_known_good = b;
            }
            if let Some(b) = tbl.get("remote_cache_check").and_then(|v| v.as_bool()) {
                fallback.remote_cache_check = b;
            }
            if let Some(arr) = tbl.get("remote_caches").and_then(|v| v.as_array()) {
                fallback.remote_caches = toml_string_vec(arr, "fallback.remote_caches")?;
            }
        }

        let mut packages = PackagesConfig::default();
        if let Some(tbl) = root.get("packages").and_then(|v| v.as_table()) {
            if let Some(m) = tbl.get("mode").and_then(|v| v.as_str()) {
                packages.mode = PackageMode::parse(m)?;
            }
            if let Some(arr) = tbl.get("include").and_then(|v| v.as_array()) {
                packages.include = toml_string_vec(arr, "packages.include")?;
            }
            if let Some(arr) = tbl.get("exclude").and_then(|v| v.as_array()) {
                packages.exclude = toml_string_vec(arr, "packages.exclude")?;
            }
            if let Some(pol_tbl) = tbl.get("policy").and_then(|v| v.as_table()) {
                for (pkg, entry) in pol_tbl {
                    let pt = entry.as_table().ok_or_else(|| {
                        NfuError::Config(format!("nfu.toml: packages.policy.{} must be a table", pkg))
                    })?;
                    let allow_local_build = pt
                        .get("allow_local_build")
                        .or_else(|| pt.get("allowLocalBuild"))
                        .and_then(|v| v.as_bool());
                    let check_attr = pt
                        .get("check_attr")
                        .or_else(|| pt.get("checkAttr"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    packages.policy.insert(
                        pkg.clone(),
                        PackagePolicyOverride {
                            allow_local_build,
                            check_attr,
                        },
                    );
                }
            }
        }

        let mut targets = BTreeMap::new();
        let target_tbl = root
            .get("targets")
            .and_then(|v| v.as_table())
            .ok_or_else(|| NfuError::Config("nfu.toml: missing [targets.<name>] section".to_string()))?;
        for (name, val) in target_tbl {
            let t = val
                .as_table()
                .ok_or_else(|| NfuError::Config(format!("nfu.toml: targets.{} must be a table", name)))?;
            let t_type = t
                .get("type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| NfuError::Config(format!("nfu.toml: targets.{}.type is required", name)))?;
            let attr = t
                .get("attr")
                .and_then(|v| v.as_str())
                .ok_or_else(|| NfuError::Config(format!("nfu.toml: targets.{}.attr is required", name)))?
                .to_string();
            let pkgs_attr = t
                .get("pkgs_attr")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let checks = t.get("checks").and_then(|v| v.as_bool()).unwrap_or(true);
            targets.insert(
                name.clone(),
                TargetConfig {
                    name: name.clone(),
                    target_type: TargetType::parse(t_type)?,
                    attr,
                    pkgs_attr,
                    checks,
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

impl EffectivePolicy {
    pub fn from_nix_spec(spec: &JsonValue, base: &RepoConfig) -> Result<Self> {
        let obj = spec
            .as_object()
            .ok_or_else(|| NfuError::Config("programs.nfu._internal.spec must be a JSON object".to_string()))?;
        let build_command = match obj.get("buildCommand") {
            Some(v) if !matches!(v, JsonValue::Null) => parse_json_build_command(v)?,
            _ => base.build_command.clone(),
        };
        let mut inputs = base.inputs.clone();
        if let Some(in_obj) = obj.get("inputs").and_then(|v| v.as_object()) {
            if let Some(p) = in_obj.get("primary").and_then(|v| v.as_str()) {
                inputs.primary = p.to_string();
            }
            if let Some(s_val) = in_obj.get("stable") {
                inputs.stable = s_val
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
            }
        }

        let mut fallback = base.fallback.clone();
        if let Some(fb) = obj.get("fallback").and_then(|v| v.as_object()) {
            if let Some(b) = fb.get("enable").and_then(|v| v.as_bool()) {
                fallback.enable = b;
            }
            if let Some(b) = fb.get("preferBinaryCache").and_then(|v| v.as_bool()) {
                fallback.prefer_binary_cache = b;
            }
            if let Some(b) = fb.get("allowStable").and_then(|v| v.as_bool()) {
                fallback.allow_stable = b;
            }
            if let Some(b) = fb.get("allowLastKnownGood").and_then(|v| v.as_bool()) {
                fallback.allow_last_known_good = b;
            }
            if let Some(b) = fb.get("remoteCacheCheck").and_then(|v| v.as_bool()) {
                fallback.remote_cache_check = b;
            }
            if let Some(arr) = fb.get("remoteCaches").and_then(|v| v.as_array()) {
                fallback.remote_caches = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
            }
        }

        let mut packages = PackagesConfig::default();
        if let Some(pk) = obj.get("packages").and_then(|v| v.as_object()) {
            if let Some(m) = pk.get("mode").and_then(|v| v.as_str()) {
                packages.mode = PackageMode::parse(m)?;
            }
            if let Some(arr) = pk.get("include").and_then(|v| v.as_array()) {
                packages.include = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
            }
            if let Some(arr) = pk.get("exclude").and_then(|v| v.as_array()) {
                packages.exclude = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
            }
            if let Some(pol) = pk.get("policy").and_then(|v| v.as_object()) {
                for (name, val) in pol {
                    if let Some(po) = val.as_object() {
                        packages.policy.insert(
                            name.clone(),
                            PackagePolicyOverride {
                                allow_local_build: po
                                    .get("allowLocalBuild")
                                    .and_then(|v| v.as_bool()),
                                check_attr: po
                                    .get("checkAttr")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string()),
                            },
                        );
                    }
                }
            }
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

pub fn parse_managed_packages(val: &JsonValue) -> Result<Vec<ManagedPackage>> {
    let arr = val
        .as_array()
        .ok_or_else(|| NfuError::Config("discovered packages payload must be a JSON array".to_string()))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| NfuError::Config("discovered package entry must be a JSON object".to_string()))?;
        let attr = obj
            .get("attr")
            .and_then(|v| v.as_str())
            .ok_or_else(|| NfuError::Config("discovered package missing 'attr'".to_string()))?
            .to_string();
        let check_attr = obj
            .get("checkAttr")
            .and_then(|v| v.as_str())
            .unwrap_or(&attr)
            .to_string();
        let allow_local_build = obj
            .get("allowLocalBuild")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let eval_ok = obj.get("evalOk").and_then(|v| v.as_bool()).unwrap_or(false);
        let drv_path = obj
            .get("drvPath")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let version = obj
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push(ManagedPackage {
            attr,
            check_attr,
            allow_local_build,
            eval_ok,
            drv_path,
            version,
        });
    }
    Ok(out)
}

fn toml_string_vec(arr: &[TomlValue], field: &str) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v
            .as_str()
            .ok_or_else(|| NfuError::Config(format!("nfu.toml: {} elements must be strings", field)))?;
        out.push(s.to_string());
    }
    Ok(out)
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

fn parse_toml_build_command(val: &TomlValue) -> Result<Option<Vec<String>>> {
    match val {
        TomlValue::String(s) => {
            if s.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(expand_binary_shorthand(s.trim())))
            }
        }
        TomlValue::Array(arr) => {
            let argv = toml_string_vec(arr, "build_command")?;
            if argv.is_empty() || argv[0].trim().is_empty() {
                return Err(NfuError::Config(
                    "nfu.toml: build_command array must contain a non-empty executable".to_string(),
                ));
            }
            Ok(Some(argv))
        }
        _ => Err(NfuError::Config(
            "nfu.toml: build_command must be a string or an array of strings".to_string(),
        )),
    }
}

fn parse_json_build_command(val: &JsonValue) -> Result<Option<Vec<String>>> {
    match val {
        JsonValue::String(s) => {
            if s.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(expand_binary_shorthand(s.trim())))
            }
        }
        JsonValue::Array(arr) => {
            let mut argv = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    NfuError::Config("programs.nfu.buildCommand elements must be strings".to_string())
                })?;
                argv.push(s.to_string());
            }
            if argv.is_empty() || argv[0].trim().is_empty() {
                return Err(NfuError::Config(
                    "programs.nfu.buildCommand list must contain a non-empty executable".to_string(),
                ));
            }
            Ok(Some(argv))
        }
        JsonValue::Null => Ok(None),
        _ => Err(NfuError::Config(
            "programs.nfu.buildCommand must be a string, list of strings, or null".to_string(),
        )),
    }
}
