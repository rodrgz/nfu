use std::path::Path;

use crate::lockfile::NfuLock;
use crate::policy::{PackageMode, TargetType};
use crate::resolution::{FlakeInspectorPort, NixFailureKind};

use super::promote::BaselineError;
use super::workspace::{self, GitWorkspacePort};
use super::{InitOptions, InitReport, Result, TransactionDeps, TransactionError};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn init(&mut self, opts: &InitOptions) -> Result<InitReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        let toml_path = repo.root().join("nfu.toml");
        let lock_path = repo.root().join("nfu.lock");

        workspace::check_repo_lock_paths(repo, "nfu.lock")?;
        repo.check_safe_path(Path::new("nfu.toml"))?;
        if repo.file_exists(&toml_path) && !opts.force {
            return Err(TransactionError::Failure(format!(
                "'{}' already exists (pass --force to overwrite)",
                toml_path.display()
            )));
        }

        let (primary_input, secondary_input) = self.detect_initial_inputs()?;
        let DetectedTarget {
            name: detected_target,
            kind: detected_type,
            attr: detected_attr,
            warning: discovery_warning,
        } = detect_flake_target(self.nix, repo.root(), opts.target.as_deref())?;
        // Every section recognized by detect_flake_target supports auto discovery.
        let effective_mode = opts.mode.unwrap_or(PackageMode::Auto);

        let toml_content = render_init_toml(
            &primary_input,
            secondary_input.as_deref(),
            &detected_target,
            detected_type,
            &detected_attr,
            effective_mode,
        );
        repo.write_file(&toml_path, &toml_content)?;

        let created_lock = if !repo.file_exists(&lock_path) || opts.force {
            repo.write_file(&lock_path, &NfuLock::empty().to_pretty_string()?)?;
            true
        } else {
            false
        };

        let baseline_validated = if opts.validate_baseline
            && repo.has_commits()
            && repo.file_exists(&repo.root().join("flake.lock"))
        {
            self.validate_initial_baseline(&detected_target)?
        } else {
            false
        };

        let snippet = render_init_snippet(&primary_input, &detected_target, effective_mode);

        Ok(InitReport {
            discovery_warning,
            created_toml: true,
            created_lock,
            detected_target,
            detected_type,
            detected_attr,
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

    fn validate_initial_baseline(&mut self, detected_target: &str) -> Result<bool> {
        let cfg = self.load_config()?;
        let target_cfg = cfg.select_target(Some(detected_target))?;
        let head = self.repo.head_sha()?;
        match self.confirm_baseline_build(&cfg, target_cfg, &head, false) {
            Ok(record) => {
                self.history.append(&record)?;
                Ok(true)
            }
            Err(BaselineError::Fatal(err)) => Err(err),
            Err(BaselineError::Network(msg) | BaselineError::Failed(msg)) => {
                Err(TransactionError::Failure(format!(
                    "baseline validation failed (nfu.toml and nfu.lock were written and kept on disk): {msg}"
                )))
            }
        }
    }
}

fn render_init_toml(
    primary_input: &str,
    secondary_input: Option<&str>,
    detected_target: &str,
    detected_type: TargetType,
    detected_attr: &str,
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
    let order = if secondary_input.is_some() {
        r#"["primary", "last_known_good", "secondary"]"#
    } else {
        r#"["primary", "last_known_good"]"#
    };
    format!(
        r#"version = 1
lock_file = "nfu.lock"

[inputs]
primary = {primary}
secondary = {secondary}

[targets.{target}]
type = "{ttype}"
attr = {attr}
checks = true

[fallback]
enable = true
order = {order}

[packages]
{packages_block}"#,
        primary = toml::Value::String(primary_input.to_owned()),
        secondary = toml::Value::String(secondary_input.unwrap_or_default().to_owned()),
        target = toml::Value::String(detected_target.to_owned()),
        ttype = detected_type.as_str(),
        attr = toml::Value::String(detected_attr.to_owned()),
    )
}

fn render_init_snippet(
    primary_input: &str,
    detected_target: &str,
    effective_mode: PackageMode,
) -> String {
    let explicit_note = if effective_mode == PackageMode::Explicit {
        "\n# Note: mode = \"explicit\" starts with include = []. Add package names in nfu.toml\n# before running `nfu plan` / `nfu update` (or re-run `nfu init --mode auto --force`).\n"
    } else {
        ""
    };
    format!(
        r#"# 1. Add to your flake.nix inputs:
inputs.nfu = {{
  url = "github:rodrgz/nfu";
  inputs.nixpkgs.follows = {primary};
}};

# 2. Add to your nixpkgs overlays (in flake.nix or overlays/default.nix):
nfu = inputs.nfu.lib.mkOverlay {{
  inherit inputs;
  target = {target}; # use the matching target for each host
  lockFile = ./nfu.lock; # adjust relative path if inside overlays/default.nix
}};

# 3. (Optional) To install `nfu` in PATH and configure policy in Nix, import
#    inputs.nfu.nixosModules.default (or homeManagerModules / darwinModules)
#    and set `programs.nfu.enable = true;`.
{explicit_note}
# 4. Stage new files, lock the input, and preview your first plan:
#   git add nfu.toml nfu.lock
#   nix flake update nfu
#   nix run github:rodrgz/nfu -- plan"#,
        primary = serde_json::Value::String(primary_input.to_owned()),
        target = serde_json::Value::String(detected_target.to_owned()),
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
        return Err(TransactionError::Failure(
            "target name cannot be empty".into(),
        ));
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
                return Err(TransactionError::Failure(format!(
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
