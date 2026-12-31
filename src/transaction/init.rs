use std::path::Path;

use crate::lockfile::NfuLock;
use crate::policy::{PackageMode, TargetType};
use crate::resolution::{FlakeInspectorPort, NixFailureKind};

use super::promote::restore_after_failed_write;
use super::workspace::{self, GitWorkspacePort};
use super::{InitOptions, InitReport, Result, TransactionDeps, TransactionError};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn init(&mut self, opts: &InitOptions) -> Result<InitReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let toml_path = repo.root().join("nfu.toml");
        let lock_path = repo.root().join("nfu.lock");

        workspace::check_repo_lock_paths(repo, "nfu.lock")?;
        repo.check_file_path(Path::new("nfu.toml"))?;
        let existing_config_error = || {
            TransactionError::failure(format!(
                "'{}' already exists (pass --force to overwrite)",
                toml_path.display()
            ))
        };
        if !opts.force && repo.file_exists(&toml_path) {
            return Err(existing_config_error());
        }

        let (primary_input, secondary_input) = self.detect_initial_inputs()?;
        let detected = if let Some(attr) = &opts.attr {
            DetectedTarget {
                name: opts.target.clone().unwrap_or_else(|| "default".to_owned()),
                kind: TargetType::FlakeAttr,
                attr: attr.clone(),
                warning: None,
            }
        } else {
            detect_flake_target(self.nix, repo.root(), opts.target.as_deref())?
        };
        let effective_mode = opts.mode.unwrap_or(match detected.kind {
            TargetType::FlakeAttr => PackageMode::Explicit,
            _ => PackageMode::Auto,
        });

        let toml_content = render_init_toml(
            &primary_input,
            secondary_input.as_deref(),
            &detected,
            opts.pkgs_attr.as_deref(),
            effective_mode,
        );
        repo.check_file_path(Path::new("nfu.lock"))?;
        let lock_content = (opts.force || !repo.file_exists(&lock_path))
            .then(|| NfuLock::empty().to_pretty_string())
            .transpose()?;
        let original_toml = repo.read_file_bytes(&toml_path)?;
        if !opts.force && original_toml.is_some() {
            return Err(existing_config_error());
        }

        repo.write_file(&toml_path, &toml_content)?;
        if let Some(content) = &lock_content
            && let Err(error) = repo.write_file(&lock_path, content)
        {
            return Err(restore_after_failed_write(
                repo,
                &toml_path,
                original_toml.as_deref(),
                toml_content.as_bytes(),
                error,
            ));
        }

        let baseline_validated = if opts.validate_baseline
            && repo.has_commits()?
            && repo.file_exists(&repo.root().join("flake.lock"))
        {
            self.validate_initial_baseline(&detected.name, opts.verbose)?
        } else {
            false
        };

        let snippet = if detected.kind == TargetType::FlakeAttr {
            "Next steps:\n\n   git add nfu.toml nfu.lock\n   nfu update\n   git diff HEAD\n   nfu build"
                .to_owned()
        } else {
            render_init_snippet(&primary_input, &detected, effective_mode)
        };

        Ok(InitReport {
            discovery_warning: detected.warning,
            created_lock: lock_content.is_some(),
            detected_target: detected.name,
            detected_type: detected.kind,
            detected_attr: detected.attr,
            primary_input,
            secondary_input,
            baseline_validated,
            snippet,
        })
    }

    fn detect_initial_inputs(&self) -> Result<(String, Option<String>)> {
        let flake_lock_path = self.repo.root().join("flake.lock");
        if !self.repo.file_exists(&flake_lock_path) {
            return Ok(("nixpkgs".to_string(), None));
        }
        let fl = self.load_flake_lock(&flake_lock_path)?;
        let names = fl.root_input_names();
        let primary = if names.iter().any(|n| n == "nixpkgs") {
            "nixpkgs".to_string()
        } else {
            names
                .iter()
                .find(|n| n.contains("nixpkgs"))
                .cloned()
                .unwrap_or_else(|| "nixpkgs".to_string())
        };
        let secondary = names
            .iter()
            .find(|n| {
                n.as_str() != primary
                    && matches!(n.as_str(), "secondary" | "nixpkgs-stable" | "stable")
            })
            .cloned();
        Ok((primary, secondary))
    }

    fn validate_initial_baseline(&mut self, detected_target: &str, verbose: bool) -> Result<bool> {
        let cfg = self.load_config()?;
        let target_cfg = cfg.select_target(Some(detected_target))?;
        self.build_locked(&cfg, target_cfg, None, verbose)
            .map_err(|err| match err {
                TransactionError::Interrupted => err,
                _ => err.reworded(format!(
                    "baseline validation failed after writing nfu.toml and nfu.lock: {}",
                    err.message()
                )),
            })?;
        Ok(true)
    }
}

fn render_init_toml(
    primary_input: &str,
    secondary_input: Option<&str>,
    detected: &DetectedTarget,
    pkgs_attr: Option<&str>,
    effective_mode: PackageMode,
) -> String {
    let packages_block = match effective_mode {
        PackageMode::Auto => {
            "mode = \"auto\"\n# Optional host/session exclusions (e.g. WM or core shell):\nexclude = []\n"
        }
        PackageMode::Explicit => {
            "mode = \"explicit\"\n# Add the package attribute names you want nfu to manage:\ninclude = []\n"
        }
    };
    // Local history is empty until the first build, so without earlier releases a
    // new repository would have nothing to fall back to.
    let order = if secondary_input.is_some() {
        r#"["primary", "cache:https://cache.nixos.org", "last_known_good", "secondary"]"#
    } else {
        r#"["primary", "cache:https://cache.nixos.org", "last_known_good"]"#
    };
    let pkgs_attr_line = pkgs_attr.map_or_else(String::new, |attr| {
        format!("pkgs_attr = {}\n", toml::Value::String(attr.to_owned()))
    });
    format!(
        r#"version = 1
lock_file = "nfu.lock"

[inputs]
primary = {primary}
secondary = {secondary}

[targets.{target}]
type = "{ttype}"
attr = {attr}
{pkgs_attr_line}checks = true

[fallback]
enable = true
# Tried in order. "cache:" looks for an earlier nixpkgs release on that binary cache.
order = {order}

[packages]
{packages_block}"#,
        primary = toml::Value::String(primary_input.to_owned()),
        secondary = toml::Value::String(secondary_input.unwrap_or_default().to_owned()),
        target = toml::Value::String(detected.name.clone()),
        ttype = detected.kind.as_str(),
        attr = toml::Value::String(detected.attr.clone()),
    )
}

/// The steps that follow `init`, which README.md teaches too.
fn render_init_snippet(
    primary_input: &str,
    detected: &DetectedTarget,
    effective_mode: PackageMode,
) -> String {
    let packages = match effective_mode {
        PackageMode::Explicit => {
            "In nfu.toml, replace `include = []` with the packages to check, such as
   `include = [\"chromium\"]`."
        }
        PackageMode::Auto => {
            "In nfu.toml, check the inputs and the target. nfu looks for applications in
   Home Manager. Without it, set `mode = \"explicit\"` and list packages in
   `include`."
        }
    };
    let (overlays, modules) = match detected.kind {
        TargetType::HomeManager => (
            "the `overlays` of the `pkgs` passed to homeManagerConfiguration",
            "homeManagerModules",
        ),
        TargetType::Darwin => ("`nixpkgs.overlays`", "darwinModules"),
        TargetType::Nixos | TargetType::FlakeAttr => ("`nixpkgs.overlays`", "nixosModules"),
    };
    format!(
        r#"Next steps:

1. {packages}

2. In flake.nix, add the input:

   inputs.nfu = {{
     url = "github:rodrgz/nfu";
     inputs.nixpkgs.follows = {primary};
   }};

   and the overlay, to {overlays}:

   (inputs.nfu.lib.mkOverlay {{
     inherit inputs;
     lockFile = ./nfu.lock; # relative to the file with this line
     target = {target};
   }})

3. Check the packages against your current pins, review, and build:

   git add nfu.toml nfu.lock
   nix flake lock
   nfu update --locked
   git diff HEAD
   nfu build

To install nfu permanently, import inputs.nfu.{modules}.default and set
programs.nfu.enable = true."#,
        primary = serde_json::Value::String(primary_input.to_owned()),
        target = serde_json::Value::String(detected.name.clone()),
    )
}

struct DetectedTarget {
    name: String,
    kind: TargetType,
    attr: String,
    warning: Option<String>,
}

fn detect_flake_target(
    nix: &dyn FlakeInspectorPort,
    repo_root: &Path,
    preferred: Option<&str>,
) -> Result<DetectedTarget> {
    if preferred == Some("") {
        return Err(TransactionError::failure("target name cannot be empty"));
    }
    let reason = match nix.flake_show_json(repo_root) {
        Ok(show) => {
            let sections = [
                ("nixosConfigurations", TargetType::Nixos),
                ("darwinConfigurations", TargetType::Darwin),
                ("homeConfigurations", TargetType::HomeManager),
            ];
            let mut available = Vec::new();
            let mut section_error: Option<String> = None;
            for (section, kind) in sections {
                let Some(outputs) = show.get(section).and_then(serde_json::Value::as_object) else {
                    continue;
                };
                // Real Nix reports non-NixOS sections such as homeConfigurations and
                // darwinConfigurations as opaque { "type": "unknown" } in `flake show`.
                let names: Vec<String> = if outputs
                    .get("type")
                    .is_some_and(serde_json::Value::is_string)
                {
                    match nix.flake_attr_names(repo_root, section) {
                        Ok(names) => names,
                        Err(err) if err.kind == NixFailureKind::Interrupted => {
                            return Err(TransactionError::Interrupted);
                        }
                        Err(err) => {
                            if section_error.is_none() {
                                section_error = Some(format!(
                                    "Target discovery failed for {section}: {}",
                                    err.summary
                                ));
                            }
                            continue;
                        }
                    }
                } else {
                    outputs.keys().cloned().collect()
                };
                for name in names.into_iter().filter(|name| !name.is_empty()) {
                    if preferred.is_none_or(|requested| name == requested) {
                        return Ok(DetectedTarget {
                            attr: format_attr(section, &name),
                            name,
                            kind,
                            warning: None,
                        });
                    }
                    available.push(name);
                }
            }
            if let Some(error) = section_error {
                error
            } else if let Some(name) = preferred {
                let names = if available.is_empty() {
                    "none".into()
                } else {
                    available.join(", ")
                };
                return Err(TransactionError::failure(format!(
                    "unknown target '{name}' (available targets: {names}). Check nix flake show --json."
                )));
            } else {
                "No supported target found".to_string()
            }
        }
        Err(err) if err.kind == NixFailureKind::Interrupted => {
            return Err(TransactionError::Interrupted);
        }
        Err(err) => format!("Target discovery failed: {}", err.summary),
    };
    let name = preferred.unwrap_or("default").to_string();
    let attr = format_attr("nixosConfigurations", &name);
    let warning = format!("{reason}. Assuming {attr}. Check nfu.toml before committing.");
    Ok(DetectedTarget {
        name,
        kind: TargetType::Nixos,
        attr,
        warning: Some(warning),
    })
}

fn format_attr(section: &str, key: &str) -> String {
    if key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        format!("{section}.{key}")
    } else {
        format!("{section}.{}", serde_json::Value::String(key.to_owned()))
    }
}
