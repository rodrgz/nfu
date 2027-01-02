use std::fmt::Write as _;
use std::path::Path;

use crate::lockfile::{NFU_LOCK_FILE, NfuLock};
use crate::policy::{PackageMode, PolicyError, TargetConfig, TargetType};
use crate::resolution::{FlakeInspectorPort, NixFailureKind};

use super::workspace::{self, GitWorkspacePort};
use super::{InitOptions, InitReport, Result, TransactionDeps, TransactionError};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn init(&self, opts: &InitOptions) -> Result<InitReport> {
        let repo = self.repo;
        let _run_lock = repo.acquire_run_lock()?;
        self.refuse_nfu_toml()?;
        workspace::check_repo_lock_paths(repo)?;
        if opts.target.as_deref() == Some("") {
            return Err(TransactionError::failure("target name cannot be empty"));
        }

        let (primary_input, secondary_input) = self.detect_initial_inputs()?;
        let (configured, output_warning) = self.configured_targets(opts)?;
        let (detected, configured_targets) = match configured {
            Some((target, names)) => (
                DetectedTarget {
                    name: target.name,
                    kind: target.target_type,
                    attr: target.attr,
                    warning: None,
                },
                Some(names),
            ),
            None => {
                let detected = match &opts.attr {
                    Some(attr) => DetectedTarget {
                        name: opts.target.clone().unwrap_or_else(|| "default".to_owned()),
                        kind: TargetType::of_attr(attr).ok_or_else(|| {
                            PolicyError::Invalid("--attr has a quote that is not closed".into())
                        })?,
                        attr: attr.clone(),
                        warning: None,
                    },
                    None => detect_flake_target(self.nix, repo.root(), opts.target.as_deref())?,
                };
                (detected, None)
            }
        };

        let lock_path = repo.root().join(NFU_LOCK_FILE);
        let created_lock = opts.force || !repo.file_exists(&lock_path);
        if created_lock {
            repo.write_file(&lock_path, &NfuLock::empty().to_pretty_string()?)?;
        }

        let snippet = if configured_targets.is_some() {
            format!("Next steps:\n\n{}", final_steps(&detected.name))
        } else {
            let mode = opts.mode.unwrap_or(if opts.attr.is_some() {
                PackageMode::Explicit
            } else {
                PackageMode::Auto
            });
            Snippet {
                primary: &primary_input,
                secondary: secondary_input.as_deref(),
                target: &detected,
                mode,
                pkgs_attr: opts.pkgs_attr.as_deref(),
            }
            .render(opts.attr.is_some())
        };

        let mut warnings = output_warning.into_iter().chain(detected.warning);
        let discovery_warning = warnings
            .next()
            .map(|first| warnings.fold(first, |all, warning| format!("{all}\nWarning: {warning}")));
        Ok(InitReport {
            discovery_warning,
            created_lock,
            detected_target: detected.name,
            detected_type: detected.kind,
            detected_attr: detected.attr,
            primary_input,
            secondary_input,
            configured_targets,
            snippet,
        })
    }

    /// The target that a valid `nfu` output of the checkout has for this run,
    /// with the names of all its targets, or else what is wrong with the output.
    #[allow(clippy::type_complexity)]
    fn configured_targets(
        &self,
        opts: &InitOptions,
    ) -> Result<(Option<(TargetConfig, Vec<String>)>, Option<String>)> {
        match self.read_config(self.repo.root()) {
            Ok(Ok(config)) => {
                let names: Vec<String> = config.targets.keys().cloned().collect();
                let target = config.targets.into_values().find(|target| {
                    opts.target.as_ref().is_none_or(|name| *name == target.name)
                        && opts.attr.as_ref().is_none_or(|attr| *attr == target.attr)
                });
                Ok((target.map(|target| (target, names)), None))
            }
            Ok(Err(TransactionError::Policy(error))) => Ok((
                None,
                Some(format!(
                    "the `nfu` output of flake.nix is not valid: {error}"
                )),
            )),
            Err(error) if error.kind == NixFailureKind::Interrupted => {
                Err(TransactionError::Interrupted)
            }
            Ok(Err(_)) => Ok((None, None)),
            // An output that fails, or a flake that does not evaluate yet.
            Err(error) => match self.nix.flake_attr_names(self.repo.root(), ".") {
                Ok(outputs) if outputs.iter().any(|name| name == "nfu") => Ok((
                    None,
                    Some(format!(
                        "could not read the `nfu` output of flake.nix: {}",
                        error.summary
                    )),
                )),
                Err(error) if error.kind == NixFailureKind::Interrupted => {
                    Err(TransactionError::Interrupted)
                }
                _ => Ok((None, None)),
            },
        }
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
}

/// The steps that follow the configuration of flake.nix. They name the target,
/// because `build` takes only one and other hosts may not be set up yet.
fn final_steps(target: &str) -> String {
    // Joined, a name that starts with `-` is not read as an option.
    let separator = if target.starts_with('-') { '=' } else { ' ' };
    let target = format!("--target{separator}{}", shell_word(target));
    format!(
        "   git add flake.nix nfu.lock
   nix flake lock
   nfu update --locked {target}
   git diff HEAD
   nfu build {target}"
    )
}

/// `value` as one word of a shell command.
fn shell_word(value: &str) -> String {
    let plain = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '@'));
    if plain {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

/// `value` as a Nix string.
fn nix_string(value: &str) -> String {
    let escaped = value
        .replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    format!("\"{escaped}\"")
}

/// `name` as an attribute name.
fn nix_attr_name(name: &str) -> String {
    let identifier = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '-'))
        && !matches!(
            name,
            "assert" | "else" | "if" | "in" | "inherit" | "let" | "or" | "rec" | "then" | "with"
        );
    if identifier {
        name.to_owned()
    } else {
        nix_string(name)
    }
}

/// What to paste into flake.nix. README.md teaches the same steps.
struct Snippet<'a> {
    primary: &'a str,
    secondary: Option<&'a str>,
    target: &'a DetectedTarget,
    mode: PackageMode,
    pkgs_attr: Option<&'a str>,
}

impl Snippet<'_> {
    /// `entry` is set for `--attr`, whose target gets an entry in `nfu.targets`
    /// instead of the module.
    fn render(&self, entry: bool) -> String {
        let steps = if entry {
            self.entry_steps()
        } else {
            self.module_steps()
        };
        let mut out = "Next steps:\n".to_owned();
        for (number, step) in (1..).zip(&steps) {
            let _ = write!(out, "\n{number}. {step}\n");
        }
        let _ = write!(
            out,
            "\n{}. Check the packages against your current pins, review, and build:\n\n{}",
            steps.len() + 1,
            final_steps(&self.target.name)
        );
        out
    }

    fn input_step(&self) -> String {
        format!(
            r#"In flake.nix, add the input:

   inputs.nfu = {{
     url = "github:rodrgz/nfu";
     inputs.nixpkgs.follows = {primary};
   }};

   and bind it in the arguments of outputs, with `self` and `inputs`, as in
   `outputs = {{ self, nixpkgs, nfu, ... }}@inputs:`."#,
            primary = nix_string(self.primary),
        )
    }

    fn overlay(&self) -> String {
        format!(
            r"   (inputs.nfu.lib.mkOverlay {{
     inherit inputs;
     lockFile = ./nfu.lock; # relative to the file with this line
     target = {target};
   }})",
            target = nix_string(&self.target.name),
        )
    }

    /// The policy settings that differ from the defaults, and the packages.
    fn settings(&self, indent: &str) -> String {
        let mut out = String::new();
        match self.mode {
            PackageMode::Auto => {
                let _ = writeln!(out, "{indent}packages.mode = \"auto\";");
            }
            PackageMode::Explicit => {
                let _ = writeln!(
                    out,
                    "{indent}packages.include = [ ]; # the packages to check, such as \"chromium\""
                );
            }
        }
        if self.primary != "nixpkgs" {
            let _ = writeln!(
                out,
                "{indent}inputs.primary = {};",
                nix_string(self.primary)
            );
        }
        if let Some(secondary) = self.secondary {
            let _ = writeln!(out, "{indent}inputs.secondary = {};", nix_string(secondary));
        }
        out
    }

    fn module_steps(&self) -> Vec<String> {
        let kind = self.target.kind;
        let (modules, special_args, call) = match kind {
            TargetType::Darwin => ("darwinModules", "specialArgs", "darwinSystem"),
            TargetType::HomeManager => (
                "homeManagerModules",
                "extraSpecialArgs",
                "homeManagerConfiguration",
            ),
            TargetType::Nixos | TargetType::FlakeAttr => {
                ("nixosModules", "specialArgs", "nixosSystem")
            }
        };
        let mut module = String::new();
        if kind != TargetType::HomeManager {
            let _ = write!(
                module,
                "         applyOverlay = true;\n         lockFile = ./nfu.lock; # relative to the file with this line\n         target = {};\n",
                nix_string(&self.target.name)
            );
        }
        module.push_str(&self.settings("         "));
        let overlay = if kind == TargetType::HomeManager {
            format!(
                "add the overlay to the `overlays` of the `pkgs` of that call:\n\n{}\n\n   ",
                self.overlay()
            )
        } else {
            String::new()
        };
        let module_step = format!(
            r"Pass the inputs to the modules, in the call of {call}:

   {special_args} = {{ inherit inputs; }};

   {overlay}and add this module, to its `modules` or in a file of the configuration:

   (
     {{ inputs, ... }}:
     {{
       imports = [ inputs.nfu.{modules}.default ];
       programs.nfu = {{
         enable = true;
{module}       }};
     }}
   )"
        );
        vec![
            self.input_step(),
            module_step,
            "Add the targets to the outputs, next to the configurations:\n\n   nfu.targets = nfu.lib.hosts self;".to_owned(),
        ]
    }

    fn entry_steps(&self) -> Vec<String> {
        let mut entry = format!("     attr = {};\n", nix_string(&self.target.attr));
        if let Some(pkgs_attr) = self.pkgs_attr {
            let _ = writeln!(entry, "     pkgsAttr = {};", nix_string(pkgs_attr));
        }
        let packages = self.pkgs_attr.is_some() || self.target.kind != TargetType::FlakeAttr;
        if packages {
            entry.push_str(&self.settings("     "));
        }
        let mut target_step = format!(
            "Add the target to the outputs:\n\n   nfu.targets.{} = {{\n{entry}   }};\n\n   If flake.nix sets nfu.targets already, add the entry to it.",
            nix_attr_name(&self.target.name)
        );
        if !packages {
            target_step.push_str(
                " To manage packages,\n   set pkgsAttr to the package set that the target takes them from, list them\n   in packages.include, and apply nfu.lib.mkOverlay to that set.",
            );
            return vec![target_step];
        }
        vec![
            self.input_step(),
            format!(
                "Apply the overlay to the package set that the target takes packages from:\n\n{}",
                self.overlay()
            ),
            target_step,
        ]
    }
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
    let warning =
        format!("{reason}. Assuming {attr}; replace it with the name of your configuration below.");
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
