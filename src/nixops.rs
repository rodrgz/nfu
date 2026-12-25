use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

use crate::config::{ManagedPackage, PackagesConfig, TargetConfig};
use crate::gitops::check_interrupted;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NixErrorKind {
    NetworkInconclusive,
    EvalOrBuildFailure,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{summary}")]
pub struct NixError {
    pub kind: NixErrorKind,
    pub command: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub summary: String,
}

impl NixError {
    pub fn format_diagnostic(&self) -> String {
        let mut s = format!(
            "Command: {}\nExit code: {:?}\nClassification: {:?}\nSummary: {}\n",
            self.command, self.exit_code, self.kind, self.summary
        );
        if !self.stderr.trim().is_empty() {
            s.push_str("\n--- stderr ---\n");
            s.push_str(&self.stderr);
            s.push('\n');
        }
        if !self.stdout.trim().is_empty() {
            s.push_str("\n--- stdout ---\n");
            s.push_str(&self.stdout);
            s.push('\n');
        }
        s
    }
}

#[derive(Debug, Clone, Default)]
pub struct DryRunPlan {
    pub will_be_built: Vec<String>,
    pub will_be_fetched: Vec<String>,
    pub raw_stderr: String,
}

pub fn is_network_error_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "unable to download",
        "couldn't resolve host",
        "could not resolve host",
        "failed to connect",
        "connection timed out",
        "operation timed out",
        "temporary failure in name resolution",
        "network is unreachable",
        "ssl connect error",
        "don't have internet access",
        "http error 500",
        "http error 502",
        "http error 503",
        "http error 504",
        "error querying substituter",
        "substituter returned",
    ];
    if PATTERNS.iter().any(|p| lower.contains(p)) {
        return true;
    }
    lower.contains("substituter") && lower.contains("failed")
}

pub fn parse_dry_run_output(stderr: &str) -> DryRunPlan {
    enum Section {
        None,
        Build,
        Fetch,
    }
    let mut plan = DryRunPlan {
        will_be_built: Vec::new(),
        will_be_fetched: Vec::new(),
        raw_stderr: stderr.to_string(),
    };
    let mut section = Section::None;

    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            section = Section::None;
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.ends_with("will be built:")
            && (lower.starts_with("this derivation ") || lower.starts_with("these "))
        {
            section = Section::Build;
            continue;
        }
        if lower.contains("will be fetched")
            && (lower.starts_with("this path ") || lower.starts_with("these "))
        {
            section = Section::Fetch;
            continue;
        }

        if line.starts_with(' ') || line.starts_with('\t') {
            match section {
                Section::Build => plan.will_be_built.push(trimmed.to_string()),
                Section::Fetch => plan.will_be_fetched.push(trimmed.to_string()),
                Section::None => {}
            }
        } else {
            section = Section::None;
        }
    }
    plan
}

pub fn run_nix(cwd: &Path, args: &[&str]) -> Result<Output, NixError> {
    check_interrupted().map_err(|err| {
        let msg = err.to_string();
        NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix {}", args.join(" ")),
            exit_code: None,
            stdout: String::new(),
            stderr: msg.clone(),
            summary: msg,
        }
    })?;
    Command::new("nix")
        .current_dir(cwd)
        .args(args)
        .output()
        .map_err(|e| NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix {}", args.join(" ")),
            exit_code: None,
            stdout: String::new(),
            stderr: e.to_string(),
            summary: format!("failed to spawn nix: {}", e),
        })
}

fn check_output(cmd_desc: String, out: Output) -> Result<(String, String), NixError> {
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let combined = format!("{}\n{}", stdout, stderr);
    if is_network_error_text(&combined) {
        return Err(NixError {
            kind: NixErrorKind::NetworkInconclusive,
            command: cmd_desc,
            exit_code: out.status.code(),
            stdout,
            stderr: stderr.clone(),
            summary: first_meaningful_line(&stderr)
                .unwrap_or_else(|| "network or binary cache error".to_string()),
        });
    }
    if !out.status.success() {
        return Err(NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: cmd_desc,
            exit_code: out.status.code(),
            stdout,
            stderr: stderr.clone(),
            summary: first_meaningful_line(&stderr)
                .unwrap_or_else(|| format!("command exited with {:?}", out.status.code())),
        });
    }
    Ok((stdout, stderr))
}

fn first_meaningful_line(text: &str) -> Option<String> {
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("error:") || t.starts_with("warning: unable to download") {
            return Some(t.to_string());
        }
    }
    text.lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .map(|s| s.to_string())
}

pub fn flake_show_json(cwd: &Path) -> Result<Value, NixError> {
    let args = ["flake", "show", "--json", "--no-update-lock-file", "."];
    let out = run_nix(cwd, &args)?;
    let (stdout, _) = check_output(format!("nix {}", args.join(" ")), out)?;
    serde_json::from_str(&stdout).map_err(|e| {
        let msg = e.to_string();
        NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix {}", args.join(" ")),
            exit_code: Some(0),
            stdout,
            stderr: msg.clone(),
            summary: msg,
        }
    })
}

pub fn flake_update(cwd: &Path, inputs: &[String]) -> Result<(), NixError> {
    let mut args: Vec<&str> = vec!["flake", "update"];
    for inp in inputs {
        args.push(inp.as_str());
    }
    let out = run_nix(cwd, &args)?;
    let _ = check_output(format!("nix {}", args.join(" ")), out)?;
    Ok(())
}

pub fn eval_json(cwd: &Path, installable: &str, apply: Option<&str>) -> Result<Value, NixError> {
    let mut args = vec!["eval", "--json", "--no-update-lock-file", installable];
    if let Some(expr) = apply {
        args.push("--apply");
        args.push(expr);
    }
    let out = run_nix(cwd, &args)?;
    let (stdout, _) = check_output(format!("nix {}", args.join(" ")), out)?;
    serde_json::from_str(&stdout).map_err(|e| {
        let msg = e.to_string();
        NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix {}", args.join(" ")),
            exit_code: Some(0),
            stdout,
            stderr: msg.clone(),
            summary: msg,
        }
    })
}

pub fn eval_raw(cwd: &Path, installable: &str) -> Result<String, NixError> {
    let args = ["eval", "--raw", "--no-update-lock-file", installable];
    let out = run_nix(cwd, &args)?;
    let (stdout, _) = check_output(format!("nix {}", args.join(" ")), out)?;
    Ok(stdout.trim().to_string())
}

/// Pre-flight check that separates local module / syntax evaluation errors from single-package errors.
pub fn preflight_target_eval(cwd: &Path, target: &TargetConfig) -> Result<(), NixError> {
    if let Some(pkgs_root) = target
        .target_type
        .pkgs_attr_root(&target.attr, target.pkgs_attr.as_deref())
    {
        let probe = format!("{}.hello.drvPath", pkgs_root);
        let _ = eval_raw(cwd, &probe)?;
        Ok(())
    } else {
        let args = ["flake", "metadata", "--json", "--no-update-lock-file", "."];
        let out = run_nix(cwd, &args)?;
        let _ = check_output(format!("nix {}", args.join(" ")), out)?;
        Ok(())
    }
}

/// Evaluates `programs.nfu._internal.spec` on a target if present.
/// Returns `Ok(None)` if the target does not import a `programs.nfu` module.
pub fn try_eval_module_spec(cwd: &Path, target: &TargetConfig) -> Result<Option<Value>, NixError> {
    let Some(spec_attr) = target.target_type.spec_installable(&target.attr) else {
        return Ok(None);
    };
    let args = ["eval", "--json", "--no-update-lock-file", &spec_attr];
    let out = run_nix(cwd, &args)?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if is_network_error_text(&stderr) {
        return Err(NixError {
            kind: NixErrorKind::NetworkInconclusive,
            command: format!("nix {}", args.join(" ")),
            exit_code: out.status.code(),
            stdout,
            stderr: stderr.clone(),
            summary: first_meaningful_line(&stderr)
                .unwrap_or_else(|| "network error while evaluating module spec".to_string()),
        });
    }
    if !out.status.success() {
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("does not provide attribute")
            || lower.contains("attribute 'nfu' missing")
            || lower.contains("attribute '_internal' missing")
            || lower.contains("attribute 'programs' missing")
        {
            return Ok(None);
        }
        return Err(NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix {}", args.join(" ")),
            exit_code: out.status.code(),
            stdout,
            stderr: stderr.clone(),
            summary: first_meaningful_line(&stderr)
                .unwrap_or_else(|| "module evaluation failed".to_string()),
        });
    }
    let val: Value = serde_json::from_str(&stdout).map_err(|e| {
        let msg = e.to_string();
        NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix {}", args.join(" ")),
            exit_code: Some(0),
            stdout,
            stderr: msg.clone(),
            summary: msg,
        }
    })?;
    Ok(Some(val))
}

/// Discovers managed packages using `programs.nfu._internal.discover` when module is enabled.
pub fn discover_packages_via_module(
    cwd: &Path,
    target: &TargetConfig,
) -> Result<Vec<ManagedPackage>, NixError> {
    let installable = format!(".#{}", target.attr);
    let apply = "cfg: cfg.config.programs.nfu._internal.discover cfg";
    let val = eval_json(cwd, &installable, Some(apply))?;
    crate::config::parse_managed_packages(&val).map_err(|e| {
        let msg = e.to_string();
        NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix eval {} --apply '{}'", installable, apply),
            exit_code: Some(0),
            stdout: val.to_string(),
            stderr: msg.clone(),
            summary: msg,
        }
    })
}

/// Performs pure structural auto-discovery directly from `.#<target>` when
/// `packages.mode = "auto"` is configured in `nfu.toml` without importing a
/// `programs.nfu` NixOS/Home Manager/nix-darwin module.
pub fn discover_packages_auto_standalone(
    cwd: &Path,
    target: &TargetConfig,
    primary_input: &str,
    packages_cfg: &PackagesConfig,
) -> Result<Vec<ManagedPackage>, NixError> {
    let installable = format!(".#{}", target.attr);
    let include_nix: Vec<String> = packages_cfg.include.iter().map(|s| nix_string(s)).collect();
    let exclude_nix: Vec<String> = packages_cfg.exclude.iter().map(|s| nix_string(s)).collect();
    let mut policy_entries = Vec::new();
    for (attr, pol) in &packages_cfg.policy {
        let allow = match pol.allow_local_build {
            Some(true) => "true",
            Some(false) => "false",
            None => "null",
        };
        let check = match &pol.check_attr {
            Some(c) => nix_string(c),
            None => "null".to_string(),
        };
        policy_entries.push(format!(
            "{} = {{ allowLocalBuild = {}; checkAttr = {}; }};",
            nix_string(attr),
            allow,
            check
        ));
    }

    let apply = format!(
        r#"target:
let
  includeList = [ {include} ];
  excludeList = [ {exclude} ];
  policyMap = {{ {policy} }};
  primaryName = {primary};
  internalAttrs = [ "appendOverlays" "buildPackages" "callPackage" "config" "extend" "lib" "newScope" "override" "overlays" "pkgs" "pkgsCross" "pkgsHostTarget" "pkgsStatic" "stdenv" "system" "targetPackages" ];
  excludedTrees = [ "/pkgs/data/" "/pkgs/development/libraries/" "/pkgs/os-specific/" ];
  hasPrefix = p: s: let pl = builtins.stringLength p; sl = builtins.stringLength s; in sl >= pl && builtins.substring 0 pl s == p;
  hasInfix = n: h: builtins.length (builtins.split n h) > 1;
  getPath = p: s: builtins.foldl' (c: k: if c != null && builtins.isAttrs c && builtins.hasAttr k c then c.${{k}} else null) s (builtins.filter (x: builtins.isString x && x != "") (builtins.split "\\." p));
  safeDrv = pkg: let r = builtins.tryEval (builtins.unsafeDiscardStringContext (builtins.toString pkg.drvPath)); in if r.success then r.value else null;
  safeStr = v: let r = builtins.tryEval v; in if r.success && builtins.isString r.value then r.value else "";
  safeBool = v: let r = builtins.tryEval v; in if r.success && builtins.isBool r.value then r.value else false;
  safeMain = pkg: let s = safeStr (pkg.meta.mainProgram or null); in if s != "" then s else null;
  isIndep = pkg: let pos = safeStr (pkg.meta.position or ""); in (safeMain pkg) != null && !(builtins.any (t: hasInfix t pos) excludedTrees);
  skipSet = builtins.listToAttrs (map (n: {{ name = n; value = true; }}) internalAttrs);
  tagOverlay = _final: prev: builtins.mapAttrs (name: value:
    if builtins.hasAttr name skipSet then value
    else if builtins.isAttrs value && (value.type or null) == "derivation" then
      let hasFhs = (value ? fhs) && builtins.isAttrs value.fhs && (value.fhs.type or null) == "derivation"; in
      value // {{ __nfuAttr = name; __nfuCheckAttr = name; }} // (if hasFhs then {{ fhs = value.fhs // {{ __nfuAttr = name; __nfuCheckAttr = "${{name}}.fhs"; }}; }} else {{ }})
    else value
  ) prev;
  targetPkgs = target.pkgs or target.config._module.args.pkgs;
  taggedTarget =
    if (target ? extendModules) && !(target.config ? home) then
      target.extendModules {{ modules = [ {{ nixpkgs.overlays = [ tagOverlay ]; }} ]; }}
    else if (target ? extendModules) && (target.config ? home) && (targetPkgs ? extend) then
      target.extendModules {{ modules = [ ({{ lib, ... }}: {{ _module.args.pkgs = lib.mkForce (targetPkgs.extend tagOverlay); }}) ]; }}
    else target;
  collectHm = hm:
    let
      direct = let r = builtins.tryEval (hm.home.packages or []); in if r.success && builtins.isList r.value then r.value else [];
      progs = let r = builtins.tryEval (hm.programs or {{}}); in if r.success && builtins.isAttrs r.value then r.value else {{}};
      fromProgs = builtins.concatLists (map (n:
        let en = builtins.tryEval (progs.${{n}}.enable or false); pk = builtins.tryEval (progs.${{n}}.package or null); in
        if en.success && en.value == true && pk.success && builtins.isAttrs pk.value && (pk.value.type or null) == "derivation" then [ pk.value ] else []
      ) (builtins.attrNames progs));
    in direct ++ fromProgs;
  tCfg = taggedTarget.config;
  rawCands =
    (if (tCfg ? home) && builtins.isAttrs tCfg.home then collectHm tCfg else [])
    ++ (let r = builtins.tryEval (tCfg.home-manager.users or {{}}); in if r.success && builtins.isAttrs r.value then builtins.concatLists (map (u: collectHm r.value.${{u}}) (builtins.attrNames r.value)) else []);
  excludeSet = builtins.listToAttrs (map (n: {{ name = n; value = true; }}) excludeList);
  nixpkgsPathStr = toString targetPkgs.path;
  specialInputs = (target._module.specialArgs or {{}}).inputs or {{}};
  rawPrimaryPkgs =
    if builtins.hasAttr primaryName specialInputs then
      import specialInputs.${{primaryName}} {{
        localSystem.system = targetPkgs.stdenv.hostPlatform.system;
        config = {{
          allowUnfree = targetPkgs.config.allowUnfree or false;
          permittedInsecurePackages = targetPkgs.config.permittedInsecurePackages or [];
        }};
      }}
    else null;
  isUpstream = attr: checkAttr: pkg:
    if rawPrimaryPkgs != null then
      let u = builtins.tryEval (getPath checkAttr rawPrimaryPkgs); uDrv = if u.success && u.value != null then safeDrv u.value else null; pDrv = safeDrv pkg; in
      uDrv != null && pDrv != null && uDrv == pDrv
    else let pos = safeStr (pkg.meta.position or ""); in pos != "" && hasPrefix nixpkgsPathStr pos;
  discovered = builtins.concatLists (map (pkg:
    let a = builtins.tryEval (pkg.__nfuAttr or null); c = builtins.tryEval (pkg.__nfuCheckAttr or null); in
    if !(a.success) || a.value == null then []
    else let attr = a.value; checkAttr = if c.success && c.value != null then c.value else attr; in
      if builtins.hasAttr attr excludeSet || !(isIndep pkg) || !(isUpstream attr checkAttr pkg) then []
      else [ {{ name = attr; value = {{ inherit attr checkAttr; }}; }} ]
  ) rawCands);
  additions = map (attr: {{ name = attr; value = {{ inherit attr; checkAttr = let p = policyMap.${{attr}} or {{}}; in if (p.checkAttr or null) != null then p.checkAttr else attr; }}; }}) includeList;
  merged = builtins.listToAttrs (discovered ++ additions);
  sorted = builtins.sort builtins.lessThan (builtins.attrNames merged);
in map (attr:
  let
    item = merged.${{attr}};
    up = policyMap.${{attr}} or {{}};
    checkAttr = if (up.checkAttr or null) != null then up.checkAttr else item.checkAttr;
    bRes = builtins.tryEval (getPath attr targetPkgs);
    cRes = builtins.tryEval (getPath checkAttr targetPkgs);
    drv = if cRes.success && cRes.value != null then safeDrv cRes.value else null;
    evalOk = bRes.success && bRes.value != null && cRes.success && cRes.value != null && drv != null;
    unfree = if evalOk then safeBool (bRes.value.meta.unfree or false) else false;
    version = if evalOk then safeStr (bRes.value.version or "") else "";
    allowLocalBuild = if (up.allowLocalBuild or null) != null then up.allowLocalBuild else (unfree || (checkAttr != attr));
  in {{
    inherit attr checkAttr allowLocalBuild evalOk version;
    drvPath = if evalOk then drv else "";
  }}
) sorted"#,
        include = include_nix.join(" "),
        exclude = exclude_nix.join(" "),
        policy = policy_entries.join(" "),
        primary = nix_string(primary_input),
    );

    let val = eval_json(cwd, &installable, Some(&apply))?;
    crate::config::parse_managed_packages(&val).map_err(|e| {
        let msg = e.to_string();
        NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix eval {} --apply <auto-discovery>", installable),
            exit_code: Some(0),
            stdout: val.to_string(),
            stderr: msg.clone(),
            summary: msg,
        }
    })
}

/// Resolves an explicit package list directly against `<target>.pkgs` (for flakes that
/// do not import a `programs.nfu` NixOS/Home Manager/Darwin module).
pub fn resolve_explicit_packages(
    cwd: &Path,
    target: &TargetConfig,
    packages_cfg: &PackagesConfig,
) -> Result<Vec<ManagedPackage>, NixError> {
    if packages_cfg.include.is_empty() {
        return Ok(Vec::new());
    }
    let pkgs_root = target
        .target_type
        .pkgs_attr_root(&target.attr, target.pkgs_attr.as_deref())
        .ok_or_else(|| NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: "resolve_explicit_packages".to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: "flake-attr target requires pkgs_attr in nfu.toml".to_string(),
            summary: "flake-attr target requires pkgs_attr in nfu.toml".to_string(),
        })?;

    let mut nix_items = Vec::new();
    let mut sorted = packages_cfg.include.clone();
    sorted.sort();
    sorted.dedup();
    for attr in &sorted {
        let pol = packages_cfg.policy.get(attr);
        let check_attr = pol
            .and_then(|p| p.check_attr.as_deref())
            .unwrap_or(attr.as_str());
        let allow_override = match pol.and_then(|p| p.allow_local_build) {
            Some(true) => "true",
            Some(false) => "false",
            None => "null",
        };
        nix_items.push(format!(
            "{{ attr = {}; checkAttr = {}; allowOverride = {}; }}",
            nix_string(attr),
            nix_string(check_attr),
            allow_override
        ));
    }

    let apply = format!(
        r#"pkgs:
let
  getPath = p: s:
    builtins.foldl' (c: k: if c != null && builtins.isAttrs c && builtins.hasAttr k c then c.${{k}} else null) s
      (builtins.filter (x: builtins.isString x && x != "") (builtins.split "\\." p));
  specs = [ {} ];
in map (sp:
  let
    baseRes = builtins.tryEval (getPath sp.attr pkgs);
    checkRes = builtins.tryEval (getPath sp.checkAttr pkgs);
    drvRes = if checkRes.success && checkRes.value != null then builtins.tryEval (builtins.unsafeDiscardStringContext (builtins.toString checkRes.value.drvPath)) else {{ success = false; value = ""; }};
    evalOk = baseRes.success && baseRes.value != null && checkRes.success && checkRes.value != null && drvRes.success;
    unfree = if evalOk then ((builtins.tryEval (baseRes.value.meta.unfree or false)).value or false) else false;
    version = if evalOk then ((builtins.tryEval (baseRes.value.version or "")).value or "") else "";
    allowLocalBuild = if sp.allowOverride != null then sp.allowOverride else (unfree || (sp.checkAttr != sp.attr));
  in {{
    inherit (sp) attr checkAttr;
    inherit allowLocalBuild evalOk version;
    drvPath = if evalOk then drvRes.value else "";
  }}
) specs"#,
        nix_items.join(" ")
    );

    let val = eval_json(cwd, &pkgs_root, Some(&apply))?;
    crate::config::parse_managed_packages(&val).map_err(|e| {
        let msg = e.to_string();
        NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix eval {} --apply <explicit>", pkgs_root),
            exit_code: Some(0),
            stdout: val.to_string(),
            stderr: msg.clone(),
            summary: msg,
        }
    })
}

pub fn dry_run_installables(cwd: &Path, installables: &[String]) -> Result<DryRunPlan, NixError> {
    if installables.is_empty() {
        return Ok(DryRunPlan::default());
    }
    let mut args = vec![
        "build",
        "--dry-run",
        "--no-update-lock-file",
        "--log-format",
        "raw",
    ];
    for inst in installables {
        args.push(inst.as_str());
    }
    let out = run_nix(cwd, &args)?;
    let (_, stderr) = check_output(format!("nix {}", args.join(" ")), out)?;
    Ok(parse_dry_run_output(&stderr))
}

pub const DEFAULT_REMOTE_CACHE: &str = "https://cache.nixos.org";

/// Reads configured Nix substituters (`substituters` + `extra-substituters`) from
/// `nix config show`, preserving order and deduplicating. Falls back to `https://cache.nixos.org`.
pub fn configured_substituters(cwd: &Path) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = BTreeSet::new();
    for key in ["substituters", "extra-substituters"] {
        if let Ok(out) = run_nix(cwd, &["config", "show", key]) {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for token in text.split_whitespace() {
                    if !token.is_empty() && seen.insert(token.to_string()) {
                        urls.push(token.to_string());
                    }
                }
            }
        }
    }
    if urls.is_empty() {
        urls.push(DEFAULT_REMOTE_CACHE.to_string());
    }
    urls
}

/// Checks whether the transitive runtime closure of `installable` is available
/// across the configured remote binary caches (`store_urls`).
///
/// - For a single cache, runs `nix path-info --recursive --store <url> <outPath>`.
/// - For multiple caches, first checks if any single cache holds the full recursive
///   closure; otherwise performs a batched BFS across the union of caches so packages
///   hosted on a custom cache (e.g. Cachix/Attic) with base dependencies on
///   `cache.nixos.org` are accurately recognized as cached.
pub fn remote_caches_have_closure(
    cwd: &Path,
    installable: &str,
    store_urls: &[String],
) -> Result<bool, NixError> {
    let urls: Vec<String> = if store_urls.is_empty() {
        vec![DEFAULT_REMOTE_CACHE.to_string()]
    } else {
        store_urls.to_vec()
    };

    let out_path_attr = format!("{}.outPath", installable);
    let out_path = eval_raw(cwd, &out_path_attr)?;

    // Fast path: check if any single cache holds the entire recursive closure.
    for url in &urls {
        let args = ["path-info", "--recursive", "--store", url.as_str(), &out_path];
        let out = run_nix(cwd, &args)?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let combined = format!("{}\n{}", stdout, stderr);
        if is_network_error_text(&combined) {
            return Err(NixError {
                kind: NixErrorKind::NetworkInconclusive,
                command: format!("nix {}", args.join(" ")),
                exit_code: out.status.code(),
                stdout,
                stderr: stderr.clone(),
                summary: first_meaningful_line(&stderr)
                    .unwrap_or_else(|| format!("remote binary cache '{}' query failed", url)),
            });
        }
        if out.status.success() {
            return Ok(true);
        }
    }

    if urls.len() <= 1 {
        return Ok(false);
    }

    // Split-cache closure BFS: verify every reachable store path exists in at least one cache.
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut frontier: Vec<String> = vec![out_path];

    while !frontier.is_empty() {
        let mut unresolved: Vec<String> = frontier
            .drain(..)
            .filter(|p| visited.insert(p.clone()))
            .collect();
        if unresolved.is_empty() {
            break;
        }
        let mut next_refs: BTreeSet<String> = BTreeSet::new();

        for url in &urls {
            if unresolved.is_empty() {
                break;
            }
            let (found_paths, refs) = query_batch_path_info(cwd, url, &unresolved)?;
            for r in refs {
                if !visited.contains(&r) {
                    next_refs.insert(r);
                }
            }
            unresolved.retain(|p| !found_paths.contains(p));
        }

        if !unresolved.is_empty() {
            return Ok(false);
        }
        frontier.extend(next_refs);
    }

    Ok(true)
}

fn query_batch_path_info(
    cwd: &Path,
    store_url: &str,
    paths: &[String],
) -> Result<(BTreeSet<String>, Vec<String>), NixError> {
    let mut args = vec!["path-info", "--json", "--store", store_url];
    for p in paths {
        args.push(p.as_str());
    }
    let out = run_nix(cwd, &args)?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let combined = format!("{}\n{}", stdout, stderr);
    if is_network_error_text(&combined) {
        return Err(NixError {
            kind: NixErrorKind::NetworkInconclusive,
            command: format!("nix {}", args.join(" ")),
            exit_code: out.status.code(),
            stdout,
            stderr: stderr.clone(),
            summary: first_meaningful_line(&stderr)
                .unwrap_or_else(|| format!("remote binary cache '{}' query failed", store_url)),
        });
    }

    // Note: `nix path-info --json` may exit non-zero when some requested paths are missing
    // while still printing JSON for found paths (or printing nothing). Parse what is valid.
    let mut found = BTreeSet::new();
    let mut refs = Vec::new();
    if let Ok(val) = serde_json::from_str::<Value>(stdout.trim()) {
        // Nix 2.19+ object format: { "/nix/store/...": { "references": [...] } | null }
        if let Some(obj) = val.as_object() {
            for (path_key, info) in obj {
                if let Some(info_obj) = info.as_object() {
                    found.insert(path_key.clone());
                    if let Some(ref_arr) = info_obj.get("references").and_then(|v| v.as_array()) {
                        for r in ref_arr {
                            if let Some(rs) = r.as_str() {
                                refs.push(rs.to_string());
                            }
                        }
                    }
                }
            }
        } else if let Some(arr) = val.as_array() {
            // Older Nix array format: [ { "path": "/nix/store/...", "references": [...] } ]
            for entry in arr {
                if let Some(eobj) = entry.as_object() {
                    if let Some(p) = eobj.get("path").and_then(|v| v.as_str()) {
                        found.insert(p.to_string());
                        if let Some(ref_arr) = eobj.get("references").and_then(|v| v.as_array()) {
                            for r in ref_arr {
                                if let Some(rs) = r.as_str() {
                                    refs.push(rs.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok((found, refs))
}

pub fn resolve_build_invocation(
    build_command: Option<&[String]>,
    installable: &str,
    stream_output: bool,
) -> (String, Vec<String>) {
    // Only delegate to a user-configured build wrapper when streaming live
    // verbose output; captured runs always invoke `nix` directly so stderr
    // error classification remains deterministic.
    if stream_output {
        if let Some(template) = build_command {
            if let Some((bin, rest)) = template.split_first() {
                let mut replaced = false;
                let mut args: Vec<String> = rest
                    .iter()
                    .map(|arg| {
                        if arg.contains("{target}") {
                            replaced = true;
                            arg.replace("{target}", installable)
                        } else {
                            arg.clone()
                        }
                    })
                    .collect();
                if !replaced {
                    args.push(installable.to_string());
                }
                return (bin.clone(), args);
            }
        }
    }
    (
        "nix".to_string(),
        vec![
            "build".to_string(),
            "--no-link".to_string(),
            "--no-update-lock-file".to_string(),
            installable.to_string(),
        ],
    )
}

pub fn build_no_link(
    cwd: &Path,
    installable: &str,
    build_command: Option<&[String]>,
    stream_output: bool,
) -> Result<(), NixError> {
    check_interrupted().map_err(|err| {
        let msg = err.to_string();
        NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: format!("nix build --no-link --no-update-lock-file {}", installable),
            exit_code: None,
            stdout: String::new(),
            stderr: msg.clone(),
            summary: msg,
        }
    })?;

    let (bin, args) = resolve_build_invocation(build_command, installable, stream_output);
    let cmd_desc = format!("{} {}", bin, args.join(" "));

    if stream_output {
        eprintln!("[nfu] $ {}", cmd_desc);
        let status = Command::new(&bin)
            .current_dir(cwd)
            .args(&args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| NixError {
                kind: NixErrorKind::EvalOrBuildFailure,
                command: cmd_desc.clone(),
                exit_code: None,
                stdout: String::new(),
                stderr: e.to_string(),
                summary: format!("failed to spawn {}: {}", bin, e),
            })?;
        if !status.success() {
            return Err(NixError {
                kind: NixErrorKind::EvalOrBuildFailure,
                command: cmd_desc,
                exit_code: status.code(),
                stdout: String::new(),
                stderr: "(output streamed live to terminal because --verbose was enabled)"
                    .to_string(),
                summary: format!("build exited with {:?}", status.code()),
            });
        }
        return Ok(());
    }

    let out = Command::new(&bin)
        .current_dir(cwd)
        .args(&args)
        .output()
        .map_err(|e| NixError {
            kind: NixErrorKind::EvalOrBuildFailure,
            command: cmd_desc.clone(),
            exit_code: None,
            stdout: String::new(),
            stderr: e.to_string(),
            summary: format!("failed to spawn {}: {}", bin, e),
        })?;
    let _ = check_output(cmd_desc, out)?;
    Ok(())
}

pub fn flake_check(cwd: &Path, stream_output: bool) -> Result<(), NixError> {
    let args = ["flake", "check", "--no-update-lock-file"];
    let cmd_desc = format!("nix {}", args.join(" "));
    if stream_output {
        eprintln!("[nfu] $ {}", cmd_desc);
        let status = Command::new("nix")
            .current_dir(cwd)
            .args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| NixError {
                kind: NixErrorKind::EvalOrBuildFailure,
                command: cmd_desc.clone(),
                exit_code: None,
                stdout: String::new(),
                stderr: e.to_string(),
                summary: format!("failed to spawn nix: {}", e),
            })?;
        if !status.success() {
            return Err(NixError {
                kind: NixErrorKind::EvalOrBuildFailure,
                command: cmd_desc,
                exit_code: status.code(),
                stdout: String::new(),
                stderr: "(output streamed live to terminal because --verbose was enabled)"
                    .to_string(),
                summary: format!("nix flake check exited with {:?}", status.code()),
            });
        }
        return Ok(());
    }
    let out = run_nix(cwd, &args)?;
    let _ = check_output(cmd_desc, out)?;
    Ok(())
}

/// Returns true when a `.drv` file explicitly declares itself as a trivial
/// local-only derivation (`preferLocalBuild = true` or `allowSubstitutes = false`),
/// such as lightweight `makeWrapper`/`symlinkJoin` wrappers (e.g. `gradle`, `zathura`).
/// Hydra does not cache these; only non-trivial derivations represent a real cache miss.
pub fn is_trivial_local_drv(drv_path: &str) -> bool {
    let Ok(content) = fs::read_to_string(drv_path) else {
        return false;
    };
    is_trivial_local_drv_content(&content)
}

pub fn is_trivial_local_drv_content(content: &str) -> bool {
    // Classic ATerm .drv env entries
    content.contains("(\"preferLocalBuild\",\"1\")")
        || content.contains("(\"allowSubstitutes\",\"\")")
        || content.contains("(\"allowSubstitutes\",\"0\")")
        // __structuredAttrs JSON embedded in .drv env
        || content.contains("\\\"preferLocalBuild\\\":true")
        || content.contains("\\\"allowSubstitutes\\\":false")
}

pub fn filter_non_trivial_drvs(drvs: &[String]) -> Vec<String> {
    drvs.iter()
        .filter(|d| !is_trivial_local_drv(d))
        .cloned()
        .collect()
}

pub fn drv_short_names(drvs: &[String], max_items: usize) -> String {
    let mut names = BTreeSet::new();
    for drv in drvs {
        let base = drv.rsplit('/').next().unwrap_or(drv);
        // Strip 32-char nix store hash + '-' prefix and '.drv' suffix when present.
        let stripped = if base.len() > 33 && base.as_bytes()[32] == b'-' {
            &base[33..]
        } else {
            base
        };
        let clean = stripped.strip_suffix(".drv").unwrap_or(stripped);
        names.insert(clean.to_string());
    }
    let collected: Vec<String> = names.into_iter().take(max_items).collect();
    collected.join(", ")
}

fn nix_string(s: &str) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '$' => out.push_str("\\$"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dry_run_builds_and_fetches() {
        let stderr = "\
these 2 derivations will be built:
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-python3.13-pykeepass-4.2.0.drv
  /nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-qutebrowser-3.7.0.drv
these 1 paths will be fetched (1.2 MiB download, 5.0 MiB unpacked):
  /nix/store/cccccccccccccccccccccccccccccccc-foo
";
        let plan = parse_dry_run_output(stderr);
        assert_eq!(plan.will_be_built.len(), 2);
        assert_eq!(plan.will_be_fetched.len(), 1);
        assert_eq!(
            drv_short_names(&plan.will_be_built, 4),
            "python3.13-pykeepass-4.2.0, qutebrowser-3.7.0"
        );
    }

    #[test]
    fn detects_network_warning_even_on_exit_zero() {
        let stderr = "warning: unable to download 'https://cache.nixos.org/abc.narinfo': Couldn't resolve host name (6)\nthese 1 derivations will be built:\n  /nix/store/x-qutebrowser.drv\n";
        assert!(is_network_error_text(stderr));
    }

    #[test]
    fn detects_trivial_local_drv_flags() {
        assert!(is_trivial_local_drv_content(
            r#"Derive([("out","/nix/store/x","","")],[],[],"x86_64-linux","/bin/sh",[], [("allowSubstitutes",""),("preferLocalBuild","1")])"#
        ));
        assert!(is_trivial_local_drv_content(
            r#"Derive([],[],[],"x86_64-linux","/bin/sh",[], [("__json","{\"allowSubstitutes\":false,\"preferLocalBuild\":true}")])"#
        ));
        assert!(!is_trivial_local_drv_content(
            r#"Derive([],[],[],"x86_64-linux","/bin/sh",[], [("name","television-0.15.9")])"#
        ));
    }

    #[test]
    fn resolves_custom_build_command_templates() {
        let target = ".#nixosConfigurations.lambda.config.system.build.toplevel";
        let tpl = vec![
            "my-builder".to_string(),
            "--ref={target}".to_string(),
            "--no-link".to_string(),
        ];
        let (bin, args) = resolve_build_invocation(Some(&tpl), target, true);
        assert_eq!(bin, "my-builder");
        assert_eq!(args, vec![format!("--ref={}", target), "--no-link".to_string()]);

        // Captured runs always use standard `nix`.
        let (cap_bin, _) = resolve_build_invocation(Some(&tpl), target, false);
        assert_eq!(cap_bin, "nix");

        // Templates omitting `{target}` append it automatically.
        let no_ph = vec!["wrapper".to_string(), "--verbose".to_string()];
        let (b2, a2) = resolve_build_invocation(Some(&no_ph), target, true);
        assert_eq!(b2, "wrapper");
        assert_eq!(a2, vec!["--verbose".to_string(), target.to_string()]);
    }
}
