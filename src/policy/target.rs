use serde::{Deserialize, Serialize};

use super::{PolicyError, Result};

/// Target classification and Nix installable projection.
///
/// Intentional Shared Kernel (P19) for the Nix target vocabulary shared by
/// `policy`, `resolution`, `transaction`, and `nix`.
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

    pub fn supports_module_discovery(&self) -> bool {
        matches!(self, Self::Nixos | Self::Darwin | Self::HomeManager)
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

impl TargetConfig {
    pub fn build_installable(&self) -> String {
        self.target_type.build_installable(&self.attr)
    }

    pub fn pkgs_attr_root(&self) -> Option<String> {
        self.target_type
            .pkgs_attr_root(&self.attr, self.pkgs_attr.as_deref())
    }

    pub fn pkg_installable(&self, pkg_check_attr: &str) -> Result<String> {
        self.target_type
            .pkg_installable(&self.attr, self.pkgs_attr.as_deref(), pkg_check_attr)
    }
}
