use super::promote::BaselineError;
use super::*;

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn init(&mut self, opts: &InitOptions) -> Result<InitReport> {
        let repo = self.repo;
        let toml_path = repo.root().join("nfu.toml");
        let lock_path = repo.root().join("nfu.lock");

        workspace::check_lock_paths(repo.root(), "nfu.lock")?;
        crate::shared::fs_atomic::check_path(repo.root(), Path::new("nfu.toml"))
            .map_err(workspace::GitError::from)?;
        if repo.file_exists(&toml_path) && !opts.force {
            return Err(TransactionError::Failure(format!(
                "'{}' already exists (pass --force to overwrite)",
                toml_path.display()
            )));
        }

        // Detect primary/secondary inputs from flake.lock if present.
        let (primary_input, secondary_input) = if repo.file_exists(&repo.root().join("flake.lock"))
        {
            let fl = self.load_flake_lock(&repo.root().join("flake.lock"))?;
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
            (primary, secondary)
        } else {
            ("nixpkgs".to_string(), Some("nixpkgs-stable".to_string()))
        };

        // Detect target via `nix flake show --json` when available.
        let (detected_target, detected_type, detected_attr) =
            detect_flake_target(self.nix, repo.root(), opts.target.as_deref())?;

        let effective_mode = opts.mode.clone().unwrap_or_else(|| {
            if detected_type.supports_module_discovery() {
                PackageMode::Auto
            } else {
                PackageMode::Explicit
            }
        });

        if effective_mode == PackageMode::Auto && !detected_type.supports_module_discovery() {
            return Err(TransactionError::Failure(
            "--mode auto is only supported for nixos, darwin, and home-manager targets; use --mode explicit for flake-attr targets"
                .to_string(),
        ));
        }

        let secondary_line = match &secondary_input {
            Some(s) => format!("secondary = \"{}\"\n", s),
            None => "# secondary = \"nixpkgs-stable\"\n".to_string(),
        };

        let packages_block = match effective_mode {
        PackageMode::Auto => {
            "mode = \"auto\"\n# Optional host/session exclusions (e.g. WM or core shell):\nexclude = []\n"
                .to_string()
        }
        PackageMode::Explicit => {
            "mode = \"explicit\"\n# Add the package attribute names you want nfu to manage:\ninclude = []\n"
                .to_string()
        }
    };

        let toml_content = format!(
            r#"version = 1
lock_file = "nfu.lock"

[inputs]
primary = "{primary}"
{secondary_line}
[targets."{target}"]
type = "{ttype}"
attr = "{attr}"
checks = true

[fallback]
enable = true
prefer_binary_cache = true
prefer_secondary_over_last_known_good = false
allow_secondary = true
allow_last_known_good = true

[packages]
{packages_block}"#,
            primary = primary_input,
            secondary_line = secondary_line,
            target = detected_target,
            ttype = detected_type.as_str(),
            attr = detected_attr.replace('"', "\\\""),
            packages_block = packages_block
        );

        repo.write_file(&toml_path, &toml_content)?;

        let created_lock = if !repo.file_exists(&lock_path) || opts.force {
            repo.write_file(&lock_path, &NfuLock::empty().to_pretty_string())?;
            true
        } else {
            false
        };

        let mut baseline_validated_sha = None;
        if opts.validate_baseline
            && repo.has_commits()
            && repo.file_exists(&repo.root().join("flake.lock"))
        {
            let cfg = self.load_config()?;
            let target_cfg = cfg.select_target(Some(&detected_target))?;
            let head = repo.head_sha()?;
            match self.confirm_baseline_build(&cfg, target_cfg, &head, false) {
                Ok(record) => {
                    self.persist_baseline(&target_cfg.name, &record)?;
                    baseline_validated_sha = Some(head);
                }
                Err(BaselineError::Fatal(err)) => return Err(err),
                Err(BaselineError::Network(msg)) | Err(BaselineError::Failed(msg)) => {
                    return Err(TransactionError::Failure(format!(
                        "baseline validation failed: {}",
                        msg
                    )));
                }
            }
        }

        let explicit_note = if effective_mode == PackageMode::Explicit {
            "\n# Note: mode = \"explicit\" starts with include = []. Add package names in nfu.toml\n# before running `nfu plan` / `nfu update` (or re-run `nfu init --mode auto --force`).\n"
        } else {
            ""
        };

        let snippet = format!(
            r#"# 1. Add to your flake.nix inputs:
inputs.nfu = {{
  url = "github:rodrgz/nfu";
  inputs.nixpkgs.follows = "{primary}";
}};

# 2. Add to your nixpkgs overlays (in flake.nix or overlays/default.nix):
nfu = inputs.nfu.lib.mkOverlay {{
  inherit inputs;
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
            primary = primary_input,
            explicit_note = explicit_note
        );

        Ok(InitReport {
            created_toml: true,
            created_lock,
            detected_target,
            detected_type,
            detected_attr,
            primary_input,
            secondary_input,
            baseline_validated_sha,
            snippet,
        })
    }
}
fn detect_flake_target(
    nix: &dyn NixToolchainPort,
    repo_root: &Path,
    preferred: Option<&str>,
) -> Result<(String, TargetType, String)> {
    let show = match nix.flake_show_json(repo_root) {
        Ok(show) => Some(show),
        Err(err) if err.kind == crate::resolution::NixFailureKind::Interrupted => {
            return Err(TransactionError::Interrupted);
        }
        Err(_) => None,
    };
    if let Some(show) = show {
        let candidates = [
            ("nixosConfigurations", TargetType::Nixos),
            ("darwinConfigurations", TargetType::Darwin),
            ("homeConfigurations", TargetType::HomeManager),
        ];
        for (section, ttype) in candidates {
            if let Some(obj) = show.get(section).and_then(|v| v.as_object()) {
                if let Some(pref) = preferred
                    && obj.contains_key(pref)
                {
                    return Ok((pref.to_string(), ttype, format_attr(section, pref)));
                }
                if let Some(first_key) = obj.keys().next() {
                    return Ok((first_key.clone(), ttype, format_attr(section, first_key)));
                }
            }
        }
    }
    let name = preferred.unwrap_or("default").to_string();
    let attr = format_attr("nixosConfigurations", &name);
    Ok((name, TargetType::Nixos, attr))
}

fn format_attr(section: &str, key: &str) -> String {
    if key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        format!("{}.{}", section, key)
    } else {
        format!("{}.\"{}\"", section, key)
    }
}
