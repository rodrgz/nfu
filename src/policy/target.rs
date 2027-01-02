use serde::{Deserialize, Serialize};

use super::{EntryPolicy, PolicyError, Result};

/// Target classification and Nix installable projection.
///
/// Intentional Shared Kernel (P19) for the Nix target vocabulary shared by
/// `policy`, `resolution`, `transaction`, and `nix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TargetType {
    Nixos,
    Darwin,
    HomeManager,
    FlakeAttr,
}

/// The components of an attribute path, split as Nix does: at each dot outside
/// double quotes. None when a quote is not closed.
fn attr_components(attr: &str) -> Option<Vec<String>> {
    let mut components = Vec::new();
    let mut component = String::new();
    let mut in_quotes = false;
    for c in attr.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            '.' if !in_quotes => components.push(std::mem::take(&mut component)),
            c => component.push(c),
        }
    }
    components.push(component);
    (!in_quotes).then_some(components)
}

impl TargetType {
    /// The kind of the target at `attr` is the set that holds it: the component
    /// before the last one. None when a quote in `attr` is not closed.
    pub(crate) fn of_attr(attr: &str) -> Option<Self> {
        let components = attr_components(attr)?;
        Some(match components.iter().rev().nth(1).map(String::as_str) {
            Some("nixosConfigurations") => Self::Nixos,
            Some("darwinConfigurations") => Self::Darwin,
            Some("homeConfigurations") => Self::HomeManager,
            _ => Self::FlakeAttr,
        })
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Nixos => "nixos",
            Self::Darwin => "darwin",
            Self::HomeManager => "home-manager",
            Self::FlakeAttr => "flake-attr",
        }
    }

    pub(crate) fn build_installable(self, attr: &str) -> String {
        match self {
            Self::Nixos => format!(".#{attr}.config.system.build.toplevel"),
            Self::Darwin => format!(".#{attr}.system"),
            Self::HomeManager => format!(".#{attr}.activationPackage"),
            Self::FlakeAttr => format!(".#{attr}"),
        }
    }

    pub(crate) fn pkgs_attr_root(
        self,
        attr: &str,
        custom_pkgs_attr: Option<&str>,
    ) -> Option<String> {
        if let Some(pkgs_attr) = custom_pkgs_attr {
            return Some(format!(".#{pkgs_attr}"));
        }
        match self {
            Self::Nixos | Self::Darwin | Self::HomeManager => Some(format!(".#{attr}.pkgs")),
            Self::FlakeAttr => None,
        }
    }

    pub(crate) fn pkg_installable(
        self,
        attr: &str,
        custom_pkgs_attr: Option<&str>,
        pkg_check_attr: &str,
    ) -> Result<String> {
        let root = self.pkgs_attr_root(attr, custom_pkgs_attr).ok_or_else(|| {
            PolicyError::Invalid(format!(
                "target '{attr}' of type 'flake-attr' requires 'pkgsAttr' to probe packages"
            ))
        })?;
        Ok(format!("{root}.{pkg_check_attr}"))
    }

    pub(crate) const fn supports_module_discovery(self) -> bool {
        matches!(self, Self::Nixos | Self::Darwin | Self::HomeManager)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetConfig {
    pub(crate) name: String,
    pub(crate) target_type: TargetType,
    pub(crate) attr: String,
    pub(crate) pkgs_attr: Option<String>,
    pub(crate) checks: bool,
    pub(crate) entry: EntryPolicy,
}

impl TargetConfig {
    pub(crate) fn build_installable(&self) -> String {
        self.target_type.build_installable(&self.attr)
    }

    pub(crate) fn pkgs_attr_root(&self) -> Option<String> {
        self.target_type
            .pkgs_attr_root(&self.attr, self.pkgs_attr.as_deref())
    }

    pub(crate) fn pkg_installable(&self, pkg_check_attr: &str) -> Result<String> {
        self.target_type
            .pkg_installable(&self.attr, self.pkgs_attr.as_deref(), pkg_check_attr)
    }
}
