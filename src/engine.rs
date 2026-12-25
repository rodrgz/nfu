use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};
use serde::Serialize;

use crate::config::{
    EffectivePolicy, ManagedPackage, PackageMode, RepoConfig, TargetConfig, TargetType,
};
use crate::error::{NfuError, Result};
use crate::gitops::{
    atomic_write_file, check_interrupted, BaseSnapshot, RepoContext, RunLock, WorktreeGuard,
};
use crate::history::{
    now_utc_iso8601, ApprovedBuildRecord, HistoryStore, PackageHistoryEntry,
};
use crate::lockfile::{
    diff_transitions, FlakeLock, LockedSource, NfuLock, OverrideEntry, OverrideReason,
    OverrideSource, OverrideTransition,
};
use crate::nixops::{self, NixError, NixErrorKind};

pub const UPDATE_INPUTS_COMMIT_MSG: &str = "chore(flake): update inputs";
pub const UPDATE_OVERRIDES_COMMIT_MSG: &str = "chore(flake): update nfu overrides";
pub const REVERT_ALL_COMMIT_MSG: &str = "revert(flake): restore all input updates";

#[derive(Debug, Clone)]
pub struct InitOptions {
    pub target: Option<String>,
    pub mode: Option<PackageMode>,
    pub validate_baseline: bool,
    pub force: bool,
}

#[derive(Debug, Clone)]
pub struct PlanOptions {
    pub target: Option<String>,
    pub inputs: Vec<String>,
    pub verbose: bool,
    pub quiet: bool,
}

#[derive(Debug, Clone)]
pub struct UpdateOptions {
    pub target: Option<String>,
    pub inputs: Vec<String>,
    pub no_commit: bool,
    pub verbose: bool,
    pub quiet: bool,
}

#[derive(Debug, Clone)]
pub struct RetryOptions {
    pub target: Option<String>,
    pub no_commit: bool,
    pub verbose: bool,
    pub quiet: bool,
}

#[derive(Debug, Clone)]
pub struct StatusOptions {
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackMode {
    All,
    Input(String),
    ToValidated,
}

#[derive(Debug, Clone)]
pub struct RollbackOptions {
    pub mode: RollbackMode,
    pub target: Option<String>,
    pub no_commit: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputDiff {
    pub name: String,
    pub old_rev: String,
    pub new_rev: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunReport {
    pub action: String,
    pub target: String,
    pub input_diffs: Vec<InputDiff>,
    pub transitions: Vec<OverrideTransition>,
    pub active_overrides: BTreeMap<String, OverrideEntry>,
    pub flake_lock_changed: bool,
    pub nfu_lock_changed: bool,
    pub promoted: bool,
    pub committed_sha: Option<String>,
    pub validated_ref_updated: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct StatusReport {
    pub target: String,
    pub validated_commit: Option<String>,
    pub last_successful_build: Option<String>,
    pub active_overrides: BTreeMap<String, OverrideEntry>,
    pub last_failure_log: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitReport {
    pub created_toml: bool,
    pub created_lock: bool,
    #[serde(rename = "target")]
    pub detected_target: String,
    #[serde(rename = "type")]
    pub detected_type: TargetType,
    #[serde(rename = "attr")]
    pub detected_attr: String,
    pub primary_input: String,
    pub stable_input: Option<String>,
    pub baseline_validated_sha: Option<String>,
    #[serde(skip)]
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RollbackReport {
    pub mode: String,
    pub message: String,
    pub committed_sha: Option<String>,
    pub recovery_commands: Vec<String>,
}

struct ProgressReporter {
    quiet: bool,
    spinner: Option<ProgressBar>,
}

impl ProgressReporter {
    fn new(quiet: bool, verbose: bool) -> Self {
        let spinner = if !quiet && !verbose && io::stderr().is_terminal() {
            let pb = ProgressBar::new_spinner();
            let style = ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner())
                .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "]);
            pb.set_style(style);
            pb.enable_steady_tick(Duration::from_millis(80));
            Some(pb)
        } else {
            None
        };
        Self { quiet, spinner }
    }

    fn status(&self, msg: impl Into<String>) {
        if self.quiet {
            return;
        }
        let msg = msg.into();
        if let Some(pb) = &self.spinner {
            pb.set_message(msg);
        } else {
            anstream::eprintln!("[nfu] {}", msg);
        }
    }

    fn clear(&self) {
        if let Some(pb) = &self.spinner {
            pb.finish_and_clear();
        }
    }
}

impl Drop for ProgressReporter {
    fn drop(&mut self) {
        self.clear();
    }
}

pub fn run_init(repo: &RepoContext, opts: &InitOptions) -> Result<InitReport> {
    let toml_path = repo.root.join("nfu.toml");
    let lock_path = repo.root.join("nfu.lock");

    if toml_path.exists() && !opts.force {
        return Err(NfuError::Config(format!(
            "'{}' already exists (pass --force to overwrite)",
            toml_path.display()
        )));
    }

    // Detect primary/stable inputs from flake.lock if present.
    let (primary_input, stable_input) = if repo.root.join("flake.lock").exists() {
        let fl = FlakeLock::load(&repo.root.join("flake.lock"))?;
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
        let stable = names
            .iter()
            .find(|n| *n == "nixpkgs-stable" || *n == "stable")
            .cloned();
        (primary, stable)
    } else {
        ("nixpkgs".to_string(), Some("nixpkgs-stable".to_string()))
    };

    // Detect target via `nix flake show --json` when available.
    let (detected_target, detected_type, detected_attr) =
        detect_flake_target(&repo.root, opts.target.as_deref());

    let effective_mode = opts.mode.clone().unwrap_or_else(|| {
        if detected_type.supports_module_discovery() {
            PackageMode::Auto
        } else {
            PackageMode::Explicit
        }
    });

    if effective_mode == PackageMode::Auto && !detected_type.supports_module_discovery() {
        return Err(NfuError::Config(
            "--mode auto is only supported for nixos, darwin, and home-manager targets; use --mode explicit for flake-attr targets"
                .to_string(),
        ));
    }

    let stable_line = match &stable_input {
        Some(s) => format!("stable = \"{}\"\n", s),
        None => "# stable = \"nixpkgs-stable\"\n".to_string(),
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
{stable_line}
[targets."{target}"]
type = "{ttype}"
attr = "{attr}"
checks = true

[fallback]
enable = true
prefer_binary_cache = true
allow_stable = true
allow_last_known_good = true

[packages]
{packages_block}"#,
        primary = primary_input,
        stable_line = stable_line,
        target = detected_target,
        ttype = detected_type.as_str(),
        attr = detected_attr.replace('"', "\\\""),
        packages_block = packages_block
    );

    atomic_write_file(&toml_path, &toml_content)?;

    let created_lock = if !lock_path.exists() || opts.force {
        atomic_write_file(&lock_path, &NfuLock::empty().to_pretty_string())?;
        true
    } else {
        false
    };

    let mut baseline_validated_sha = None;
    if opts.validate_baseline && repo.has_commits() && repo.root.join("flake.lock").exists() {
        let cfg = RepoConfig::load_from_repo(&repo.root)?;
        let target_cfg = cfg.select_target(Some(&detected_target))?;
        let history = HistoryStore::new(&repo.git_common_dir);
        let head = repo.head_sha()?;
        let res = validate_commit_as_baseline(repo, &cfg, target_cfg, &history, &head, false);
        match res {
            Ok(()) => baseline_validated_sha = Some(head),
            Err(BaselineError::Network(msg)) | Err(BaselineError::Failed(msg)) => {
                return Err(NfuError::Engine(format!("baseline validation failed: {}", msg)))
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
        stable_input,
        baseline_validated_sha,
        snippet,
    })
}

fn detect_flake_target(
    repo_root: &Path,
    preferred: Option<&str>,
) -> (String, TargetType, String) {
    if let Ok(show) = nixops::flake_show_json(repo_root) {
        let candidates = [
            ("nixosConfigurations", TargetType::Nixos),
            ("darwinConfigurations", TargetType::Darwin),
            ("homeConfigurations", TargetType::HomeManager),
        ];
        for (section, ttype) in candidates {
            if let Some(obj) = show.get(section).and_then(|v| v.as_object()) {
                if let Some(pref) = preferred {
                    if obj.contains_key(pref) {
                        return (pref.to_string(), ttype, format_attr(section, pref));
                    }
                }
                if let Some(first_key) = obj.keys().next() {
                    return (
                        first_key.clone(),
                        ttype,
                        format_attr(section, first_key),
                    );
                }
            }
        }
    }
    let name = preferred.unwrap_or("default").to_string();
    let attr = format_attr("nixosConfigurations", &name);
    (name, TargetType::Nixos, attr)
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

pub fn run_status(repo: &RepoContext, opts: &StatusOptions) -> Result<StatusReport> {
    let config = RepoConfig::load_from_repo(&repo.root)?;
    let target = config.select_target(opts.target.as_deref())?;
    let lock_path = repo.root.join(&config.lock_file);
    let nfu_lock = NfuLock::load(&lock_path)?;
    let history = HistoryStore::new(&repo.git_common_dir);

    let validated_commit = repo.get_validated_commit(&target.name);
    let last_successful_build = history
        .latest_for_target(&target.name)?
        .map(|r| r.validated_at);
    let failure_path = history.failure_log_path();
    let last_failure_log = if failure_path.exists() {
        Some(failure_path.to_string_lossy().to_string())
    } else {
        None
    };

    Ok(StatusReport {
        target: target.name.clone(),
        validated_commit,
        last_successful_build,
        active_overrides: nfu_lock.effective_overrides(&target.name),
        last_failure_log,
    })
}

pub fn run_plan(repo: &RepoContext, opts: &PlanOptions) -> Result<RunReport> {
    let _run_lock = RunLock::acquire(&repo.git_common_dir)?;
    let config = RepoConfig::load_from_repo(&repo.root)?;
    let target = config.select_target(opts.target.as_deref())?;
    let history = HistoryStore::new(&repo.git_common_dir);

    ensure_flake_lock_present(repo)?;
    let base_head = repo.head_sha()?;
    let old_flake_lock = FlakeLock::load(&repo.root.join("flake.lock"))?;
    let old_nfu_lock = NfuLock::load(&repo.root.join(&config.lock_file))?;
    let old_overrides = old_nfu_lock.effective_overrides(&target.name);

    let wt = repo.create_worktree(&base_head)?;
    // Mirror any uncommitted local tracked changes into the read-only plan worktree
    // so users can preview `nfu plan` even before committing flake/config edits.
    let dirty_files = repo.dirty_tracked_files()?;
    wt.overlay_local_tracked_changes(repo, &dirty_files)?;

    let progress = ProgressReporter::new(opts.quiet, opts.verbose);
    progress.status("Updating flake inputs in isolated worktree...");
    if opts.verbose {
        eprintln!("[nfu] worktree: {}", wt.path().display());
    }
    if let Err(e) = nixops::flake_update(wt.path(), &opts.inputs) {
        progress.clear();
        return Err(record_failure(
            &history,
            "plan",
            &target.name,
            &format!("flake update failed: {}", e.summary),
            &e.format_diagnostic(),
        ));
    }

    let cand_flake_lock = FlakeLock::load(&wt.path().join("flake.lock"))?;
    let input_diffs = compute_input_diffs(&old_flake_lock, &cand_flake_lock);

    let eval = evaluate_candidate_in_worktree(
        &wt,
        repo,
        &config,
        target,
        &history,
        &cand_flake_lock,
        &base_head,
        true,
        opts.verbose,
        &progress,
    )
    .map_err(|diag| {
        progress.clear();
        record_failure(&history, "plan", &target.name, &diag.headline, &diag.log)
    })?;
    progress.clear();

    let transitions = diff_transitions(&old_overrides, &eval.selected_overrides);
    let flake_lock_changed =
        fs::read(repo.root.join("flake.lock")).ok() != fs::read(wt.path().join("flake.lock")).ok();
    let nfu_lock_changed = !NfuLock::semantic_overrides_eq(&old_overrides, &eval.selected_overrides);

    let mut notes = vec![
        "Dry-run plan only: working directory, locks, and refs were not modified.".to_string(),
    ];
    if !eval.planned_local_builds.is_empty() {
        notes.push(format!(
            "Packages permitted to build locally (skipped during dry-run plan, verified during update): {}",
            eval.planned_local_builds.join(", ")
        ));
    }
    append_empty_packages_warning(&eval, &mut notes);

    Ok(RunReport {
        action: "plan".to_string(),
        target: target.name.clone(),
        input_diffs,
        transitions,
        active_overrides: eval.selected_overrides,
        flake_lock_changed,
        nfu_lock_changed,
        promoted: false,
        committed_sha: None,
        validated_ref_updated: false,
        notes,
    })
}

pub fn run_update(repo: &RepoContext, opts: &UpdateOptions) -> Result<RunReport> {
    let _run_lock = RunLock::acquire(&repo.git_common_dir)?;
    let config = RepoConfig::load_from_repo(&repo.root)?;
    let target = config.select_target(opts.target.as_deref())?;
    let history = HistoryStore::new(&repo.git_common_dir);

    ensure_flake_lock_present(repo)?;
    repo.ensure_index_clean()?;
    if repo.is_file_dirty("flake.lock")? {
        return Err(NfuError::Git(
            "flake.lock has uncommitted local modifications; run `nfu retry` to validate it instead"
                .to_string(),
        ));
    }
    if repo.is_file_dirty(&config.lock_file)? {
        return Err(NfuError::Git(format!(
            "{} has uncommitted local modifications; commit, revert, or run `nfu retry`",
            config.lock_file
        )));
    }

    let snapshot = BaseSnapshot::capture(repo, &config.lock_file)?;
    let mut notes = Vec::new();
    let progress = ProgressReporter::new(opts.quiet, opts.verbose);

    let dirty_other: Vec<String> = repo
        .dirty_tracked_files()?
        .into_iter()
        .filter(|f| f != "flake.lock" && f != &config.lock_file)
        .collect();
    if !dirty_other.is_empty() {
        notes.push(format!(
            "Uncommitted edits outside flake.lock/{} ({}) were left untouched; validation covers clean HEAD + candidate locks.",
            config.lock_file,
            dirty_other.join(", ")
        ));
    }

    // Step 1: On first run (no validated ref yet), confirm HEAD baseline with a build.
    if repo.get_validated_commit(&target.name).is_none() {
        progress.status(format!(
            "No validated baseline yet; confirming current HEAD ({})...",
            short_sha(&snapshot.head_sha)
        ));
        match validate_commit_as_baseline(
            repo,
            &config,
            target,
            &history,
            &snapshot.head_sha,
            opts.verbose,
        ) {
            Ok(()) => {
                notes.push(format!(
                    "Confirmed initial validated baseline at {} ({}).",
                    short_sha(&snapshot.head_sha),
                    RepoContext::validated_ref_name(&target.name)
                ));
            }
            Err(BaselineError::Network(diag)) => {
                progress.clear();
                return Err(record_failure(
                    &history,
                    "update-bootstrap",
                    &target.name,
                    "network error while confirming initial baseline",
                    &diag,
                ));
            }
            Err(BaselineError::Failed(reason)) => {
                notes.push(format!(
                    "Warning: current HEAD ({}) failed initial baseline validation ({}); continuing without a last-known-good baseline for this run.",
                    short_sha(&snapshot.head_sha),
                    reason
                ));
            }
        }
    }

    // Step 2: Create isolated worktree and generate candidate flake.lock.
    let old_flake_lock = FlakeLock::load(&repo.root.join("flake.lock"))?;
    let old_nfu_lock = NfuLock::load(&repo.root.join(&config.lock_file))?;
    let old_overrides = old_nfu_lock.effective_overrides(&target.name);

    let wt = repo.create_worktree(&snapshot.head_sha)?;
    if opts.verbose {
        eprintln!("[nfu] worktree: {}", wt.path().display());
    }
    progress.status("Updating flake inputs in isolated worktree...");
    if let Err(e) = nixops::flake_update(wt.path(), &opts.inputs) {
        progress.clear();
        return Err(record_failure(
            &history,
            "update",
            &target.name,
            &format!("nix flake update failed: {}", e.summary),
            &e.format_diagnostic(),
        ));
    }

    let cand_flake_path = wt.path().join("flake.lock");
    let cand_flake_lock_bytes = fs::read_to_string(&cand_flake_path)
        .map_err(|e| NfuError::io("read candidate flake.lock", &cand_flake_path, e))?;
    let cand_flake_lock = FlakeLock::from_str(&cand_flake_lock_bytes)?;
    let input_diffs = compute_input_diffs(&old_flake_lock, &cand_flake_lock);

    // Step 3: Reevaluate all overrides from scratch in the isolated worktree.
    let eval = evaluate_candidate_in_worktree(
        &wt,
        repo,
        &config,
        target,
        &history,
        &cand_flake_lock,
        &snapshot.head_sha,
        false,
        opts.verbose,
        &progress,
    )
    .map_err(|diag| {
        progress.clear();
        record_failure(&history, "update", &target.name, &diag.headline, &diag.log)
    })?;

    // Step 4: Full validation (nix flake check + full target build with --no-link).
    progress.status(format!("Running full validation for '{}'...", target.name));
    run_full_validation(
        &wt,
        target,
        eval.policy.build_command.as_deref(),
        opts.verbose,
    )
    .map_err(|e| {
        progress.clear();
        record_failure(
            &history,
            "update",
            &target.name,
            &format!("full validation failed: {}", e.summary),
            &e.format_diagnostic(),
        )
    })?;
    progress.clear();

    // Step 5: Verify base is intact (TOCTOU) and promote atomically.
    check_interrupted()?;
    snapshot.verify_intact(repo, &config.lock_file)?;

    promote_validated_result(
        repo,
        &config,
        target,
        &history,
        &snapshot,
        &old_nfu_lock,
        &old_overrides,
        &cand_flake_lock_bytes,
        &cand_flake_lock,
        &eval,
        input_diffs,
        opts.no_commit,
        false,
        "update",
        notes,
    )
}

pub fn run_retry(repo: &RepoContext, opts: &RetryOptions) -> Result<RunReport> {
    let _run_lock = RunLock::acquire(&repo.git_common_dir)?;
    let config = RepoConfig::load_from_repo(&repo.root)?;
    let target = config.select_target(opts.target.as_deref())?;
    let history = HistoryStore::new(&repo.git_common_dir);

    ensure_flake_lock_present(repo)?;
    repo.ensure_index_clean()?;

    let snapshot = BaseSnapshot::capture(repo, &config.lock_file)?;
    let dirty_files = repo.dirty_tracked_files()?;
    let unrelated_dirty: Vec<String> = dirty_files
        .iter()
        .filter(|f| f.as_str() != "flake.lock" && f.as_str() != config.lock_file.as_str())
        .cloned()
        .collect();
    let has_unrelated_dirty = !unrelated_dirty.is_empty();
    let mut notes = Vec::new();
    if has_unrelated_dirty {
        notes.push(format!(
            "Local edits outside flake.lock/{} ({}) were included in validation; auto-commit and validated ref update are skipped.",
            config.lock_file,
            unrelated_dirty.join(", ")
        ));
    }

    let old_nfu_lock = NfuLock::load(&repo.root.join(&config.lock_file))?;
    let old_overrides = old_nfu_lock.effective_overrides(&target.name);
    let flake_lock_path = repo.root.join("flake.lock");
    let cand_flake_lock_bytes = fs::read_to_string(&flake_lock_path)
        .map_err(|e| NfuError::io("read flake.lock", &flake_lock_path, e))?;
    let cand_flake_lock = FlakeLock::from_str(&cand_flake_lock_bytes)?;

    let head_flake_lock = repo
        .show_file_at(&snapshot.head_sha, "flake.lock")?
        .and_then(|s| FlakeLock::from_str(&s).ok());
    let input_diffs = head_flake_lock
        .as_ref()
        .map(|h| compute_input_diffs(h, &cand_flake_lock))
        .unwrap_or_default();

    // Isolated worktree seeded with HEAD + all current local tracked modifications (including flake.lock).
    let wt = repo.create_worktree(&snapshot.head_sha)?;
    if opts.verbose {
        eprintln!("[nfu] worktree: {}", wt.path().display());
    }
    wt.overlay_local_tracked_changes(repo, &dirty_files)?;
    // Always ensure current flake.lock is copied even if untracked or unchanged.
    atomic_write_file(&wt.path().join("flake.lock"), &cand_flake_lock_bytes)?;

    let progress = ProgressReporter::new(opts.quiet, opts.verbose);
    let eval_res = evaluate_candidate_in_worktree(
        &wt,
        repo,
        &config,
        target,
        &history,
        &cand_flake_lock,
        &snapshot.head_sha,
        false,
        opts.verbose,
        &progress,
    );

    let eval = match eval_res {
        Ok(ev) => ev,
        Err(diag) => {
            progress.clear();
            drop(wt);
            let mut msg =
                record_failure_msg(&history, "retry", &target.name, &diag.headline, &diag.log);
            if diag.kind == EvalFailureKind::Other {
                msg.push_str(&retry_recovery_guidance(
                    repo,
                    &config,
                    target,
                    &history,
                    opts.verbose,
                ));
            }
            return Err(NfuError::Engine(msg));
        }
    };

    progress.status(format!("Running full validation for '{}'...", target.name));
    if let Err(e) = run_full_validation(
        &wt,
        target,
        eval.policy.build_command.as_deref(),
        opts.verbose,
    ) {
        progress.clear();
        drop(wt);
        let mut msg = record_failure_msg(
            &history,
            "retry",
            &target.name,
            &format!("full validation failed: {}", e.summary),
            &e.format_diagnostic(),
        );
        if e.kind != NixErrorKind::NetworkInconclusive {
            msg.push_str(&retry_recovery_guidance(
                repo,
                &config,
                target,
                &history,
                opts.verbose,
            ));
        }
        return Err(NfuError::Engine(msg));
    }
    progress.clear();

    check_interrupted()?;
    snapshot.verify_intact(repo, &config.lock_file)?;

    promote_validated_result(
        repo,
        &config,
        target,
        &history,
        &snapshot,
        &old_nfu_lock,
        &old_overrides,
        &cand_flake_lock_bytes,
        &cand_flake_lock,
        &eval,
        input_diffs,
        opts.no_commit,
        has_unrelated_dirty,
        "retry",
        notes,
    )
}

fn retry_recovery_guidance(
    repo: &RepoContext,
    config: &RepoConfig,
    target: &TargetConfig,
    history: &HistoryStore,
    verbose: bool,
) -> String {
    let mut out = String::new();
    out.push_str("\n\nWorking directory (flake.lock and all local edits) was left intact.\n");

    let build_attr = target.target_type.build_installable(&target.attr);
    let build_suffix = build_attr.strip_prefix(".#").unwrap_or(&build_attr);

    if let Some(sha) = repo.get_validated_commit(&target.name) {
        let short = short_sha(&sha);
        out.push_str(&format!(
            "Last validated commit for '{}': {}\nBuild it in a separate worktree without modifying your working directory:\n  git worktree add --detach /tmp/nfu-recovery-{} {}\n  nix build --no-update-lock-file /tmp/nfu-recovery-{}#{}\n",
            target.name, sha, short, sha, short, build_suffix
        ));
        return out;
    }

    // No validated ref exists yet: test prior commits in isolated worktrees before offering recovery.
    out.push_str("No validated commit ref recorded yet; testing prior commits for a verified recovery baseline...\n");
    let lock_dirty = repo.is_file_dirty("flake.lock").unwrap_or(false);
    let candidates = repo
        .recent_commits_with_distinct_lock(5)
        .unwrap_or_default();
    let head_sha = repo.head_sha().ok();

    for sha in candidates {
        // If flake.lock wasn't locally edited, HEAD is the commit that just failed.
        if !lock_dirty && head_sha.as_deref() == Some(sha.as_str()) {
            continue;
        }
        if validate_commit_as_baseline(repo, config, target, history, &sha, verbose).is_ok() {
            let short = short_sha(&sha);
            out.push_str(&format!(
                "Verified recovery baseline found at {} (recorded in {}):\n  git worktree add --detach /tmp/nfu-recovery-{} {}\n  nix build --no-update-lock-file /tmp/nfu-recovery-{}#{}\n",
                sha,
                RepoContext::validated_ref_name(&target.name),
                short,
                sha,
                short,
                build_suffix
            ));
            return out;
        }
    }

    out.push_str("No prior commit within the last 5 distinct locks passed validation automatically.\n");
    out
}

pub fn run_rollback(repo: &RepoContext, opts: &RollbackOptions) -> Result<RollbackReport> {
    let _run_lock = RunLock::acquire(&repo.git_common_dir)?;
    let config = RepoConfig::load_from_repo(&repo.root)?;
    let target = config.select_target(opts.target.as_deref())?;

    if opts.mode == RollbackMode::ToValidated {
        let sha = repo.get_validated_commit(&target.name).ok_or_else(|| {
            NfuError::Engine(format!(
                "no validated commit recorded yet for target '{}' ({})",
                target.name,
                RepoContext::validated_ref_name(&target.name)
            ))
        })?;
        let short = short_sha(&sha);
        let build_attr = target.target_type.build_installable(&target.attr);
        let build_suffix = build_attr.strip_prefix(".#").unwrap_or(&build_attr);
        let cmds = vec![
            format!("git worktree add --detach /tmp/nfu-recovery-{} {}", short, sha),
            format!(
                "nix build --no-update-lock-file /tmp/nfu-recovery-{}#{}",
                short, build_suffix
            ),
        ];
        return Ok(RollbackReport {
            mode: "to-validated".to_string(),
            message: format!(
                "Last validated commit for '{}': {} (working directory left untouched; run the commands below to build it in a separate worktree, or run `git checkout {} -- flake.lock {}` explicitly).",
                target.name, sha, sha, config.lock_file
            ),
            committed_sha: None,
            recovery_commands: cmds,
        });
    }

    ensure_flake_lock_present(repo)?;
    repo.ensure_index_clean()?;

    let (baseline_is_uncommitted, baseline_ref) = latest_update_baseline(repo, &config.lock_file)?;
    let baseline_flake_raw = repo
        .show_file_at(&baseline_ref, "flake.lock")?
        .ok_or_else(|| NfuError::Lockfile(format!("flake.lock not found at {}", baseline_ref)))?;
    let baseline_nfu_raw = repo
        .show_file_at(&baseline_ref, &config.lock_file)?
        .unwrap_or_else(|| NfuLock::empty().to_pretty_string());

    let mut changed_paths: Vec<String> = Vec::new();

    let commit_msg = match &opts.mode {
        RollbackMode::All => {
            let cur_flake = fs::read_to_string(repo.root.join("flake.lock")).unwrap_or_default();
            if cur_flake != baseline_flake_raw {
                atomic_write_file(&repo.root.join("flake.lock"), &baseline_flake_raw)?;
                changed_paths.push("flake.lock".to_string());
            }
            let cur_nfu =
                fs::read_to_string(repo.root.join(&config.lock_file)).unwrap_or_default();
            if cur_nfu != baseline_nfu_raw {
                atomic_write_file(&repo.root.join(&config.lock_file), &baseline_nfu_raw)?;
                changed_paths.push(config.lock_file.clone());
            }
            REVERT_ALL_COMMIT_MSG.to_string()
        }
        RollbackMode::Input(input_name) => {
            let cur_lock = FlakeLock::load(&repo.root.join("flake.lock"))?;
            let base_lock = FlakeLock::from_str(&baseline_flake_raw)?;
            let restored = cur_lock.restore_input_from(&base_lock, input_name)?;
            let restored_str = restored.to_pretty_string();
            let cur_raw = fs::read_to_string(repo.root.join("flake.lock")).unwrap_or_default();
            if cur_raw != restored_str {
                atomic_write_file(&repo.root.join("flake.lock"), &restored_str)?;
                changed_paths.push("flake.lock".to_string());
            }
            // If reverting the primary or stable nixpkgs input, also restore nfu.lock for consistency.
            let affects_overrides = input_name == &config.inputs.primary
                || config.inputs.stable.as_deref() == Some(input_name.as_str());
            if affects_overrides {
                let cur_nfu =
                    fs::read_to_string(repo.root.join(&config.lock_file)).unwrap_or_default();
                if cur_nfu != baseline_nfu_raw {
                    atomic_write_file(&repo.root.join(&config.lock_file), &baseline_nfu_raw)?;
                    changed_paths.push(config.lock_file.clone());
                }
            }
            format!("revert(flake): restore {}", input_name)
        }
        RollbackMode::ToValidated => unreachable!(),
    };

    if changed_paths.is_empty() {
        return Ok(RollbackReport {
            mode: "noop".to_string(),
            message: "No changes to revert.".to_string(),
            committed_sha: None,
            recovery_commands: Vec::new(),
        });
    }

    if baseline_is_uncommitted {
        return Ok(RollbackReport {
            mode: "uncommitted".to_string(),
            message: format!(
                "Reverted uncommitted changes in {}; no commit created.",
                changed_paths.join(", ")
            ),
            committed_sha: None,
            recovery_commands: Vec::new(),
        });
    }

    if opts.no_commit {
        return Ok(RollbackReport {
            mode: "no-commit".to_string(),
            message: format!(
                "Reverted {} in working directory; no commit created (--no-commit).",
                changed_paths.join(", ")
            ),
            committed_sha: None,
            recovery_commands: Vec::new(),
        });
    }

    let path_refs: Vec<&str> = changed_paths.iter().map(|s| s.as_str()).collect();
    let sha = repo.stage_and_commit(&path_refs, &commit_msg)?;
    Ok(RollbackReport {
        mode: "committed".to_string(),
        message: format!(
            "Reverted {} in commit {} (validated ref preserved).",
            changed_paths.join(", "),
            short_sha(&sha)
        ),
        committed_sha: Some(sha),
        recovery_commands: Vec::new(),
    })
}

fn latest_update_baseline(repo: &RepoContext, lock_file: &str) -> Result<(bool, String)> {
    let flake_dirty = repo.is_file_dirty("flake.lock")?;
    let nfu_dirty = repo.is_file_dirty(lock_file)?;
    if flake_dirty || nfu_dirty {
        return Ok((true, "HEAD".to_string()));
    }

    let subject = repo.commit_subject("HEAD")?;
    if subject != UPDATE_INPUTS_COMMIT_MSG && subject != UPDATE_OVERRIDES_COMMIT_MSG {
        return Err(NfuError::Engine(format!(
            "no recent nfu update commit found to revert (HEAD subject: '{}')",
            subject
        )));
    }

    let changed = repo.commit_changed_files("HEAD")?;
    if changed.is_empty()
        || !changed
            .iter()
            .all(|f| f == "flake.lock" || f == lock_file)
    {
        return Err(NfuError::Engine(format!(
            "latest commit modified files outside flake.lock/{}: {}",
            lock_file,
            changed.join(", ")
        )));
    }

    if !repo.rev_exists("HEAD^") {
        return Err(NfuError::Git(
            "cannot find parent commit HEAD^ for rollback".to_string(),
        ));
    }
    Ok((false, "HEAD^".to_string()))
}

enum BaselineError {
    Network(String),
    Failed(String),
}

fn validate_commit_as_baseline(
    repo: &RepoContext,
    config: &RepoConfig,
    target: &TargetConfig,
    history: &HistoryStore,
    commit_sha: &str,
    verbose: bool,
) -> std::result::Result<(), BaselineError> {
    let wt = repo
        .create_worktree(commit_sha)
        .map_err(|e| BaselineError::Failed(e.to_string()))?;
    let flake_lock = FlakeLock::load(&wt.path().join("flake.lock"))
        .map_err(|e| BaselineError::Failed(e.to_string()))?;
    let nfu_lock = NfuLock::load(&wt.path().join(&config.lock_file))
        .map_err(|e| BaselineError::Failed(e.to_string()))?;
    let policy = resolve_effective_policy(&wt, config, target).map_err(|e| {
        if e.kind == NixErrorKind::NetworkInconclusive {
            BaselineError::Network(e.format_diagnostic())
        } else {
            BaselineError::Failed(e.summary)
        }
    })?;
    let packages = discover_packages(&wt, target, &policy).unwrap_or_default();

    run_full_validation(&wt, target, policy.build_command.as_deref(), verbose).map_err(|e| {
        if e.kind == NixErrorKind::NetworkInconclusive {
            BaselineError::Network(e.format_diagnostic())
        } else {
            BaselineError::Failed(e.summary)
        }
    })?;

    repo.update_validated_ref(&target.name, commit_sha)
        .map_err(|e| BaselineError::Failed(e.to_string()))?;
    let overrides = nfu_lock.effective_overrides(&target.name);
    let primary_locked = flake_lock
        .root_input_locked(&policy.inputs.primary)
        .map_err(|e| BaselineError::Failed(e.to_string()))?;
    let record = build_history_record(
        &target.name,
        commit_sha,
        &policy.inputs.primary,
        primary_locked,
        &packages,
        &overrides,
    );
    history
        .append(&record)
        .map_err(|e| BaselineError::Failed(e.to_string()))?;
    Ok(())
}

struct CandidateEvalResult {
    policy: EffectivePolicy,
    packages: Vec<ManagedPackage>,
    selected_overrides: BTreeMap<String, OverrideEntry>,
    planned_local_builds: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvalFailureKind {
    Network,
    LocalModule,
    Other,
}

struct EvalDiag {
    headline: String,
    log: String,
    kind: EvalFailureKind,
}

impl EvalDiag {
    fn from_error(err: NfuError, kind: EvalFailureKind) -> Self {
        let msg = err.to_string();
        Self {
            headline: msg.clone(),
            log: msg,
            kind,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_candidate_in_worktree(
    wt: &WorktreeGuard,
    repo: &RepoContext,
    config: &RepoConfig,
    target: &TargetConfig,
    history: &HistoryStore,
    candidate_flake_lock: &FlakeLock,
    base_head: &str,
    dry_run_only: bool,
    verbose: bool,
    progress: &ProgressReporter,
) -> std::result::Result<CandidateEvalResult, EvalDiag> {
    // 1. Reset overrides for this target to empty in the worktree (zero-trust reevaluation).
    let wt_lock_path = wt.path().join(&config.lock_file);
    let mut wt_nfu_lock = NfuLock::load(&wt_lock_path).unwrap_or_else(|_| NfuLock::empty());
    wt_nfu_lock.set_overrides_for_target(&target.name, config.is_multi_target(), BTreeMap::new());
    write_worktree_nfu_lock(wt, &config.lock_file, &wt_nfu_lock)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))?;

    // 2. Pre-flight check to separate local module/syntax errors from single-package failures.
    if let Err(e) = nixops::preflight_target_eval(wt.path(), target) {
        let is_net = e.kind == NixErrorKind::NetworkInconclusive;
        return Err(EvalDiag {
            headline: if is_net {
                format!("inconclusive network error during evaluation: {}", e.summary)
            } else {
                format!("local module or flake evaluation error: {}", e.summary)
            },
            log: e.format_diagnostic(),
            kind: if is_net {
                EvalFailureKind::Network
            } else {
                EvalFailureKind::LocalModule
            },
        });
    }

    // 3. Resolve effective policy (Nix programs.nfu module or nfu.toml fallback).
    let policy = resolve_effective_policy(wt, config, target).map_err(|e| EvalDiag {
        headline: if e.kind == NixErrorKind::NetworkInconclusive {
            format!("network error reading policy: {}", e.summary)
        } else {
            format!("local module error reading programs.nfu policy: {}", e.summary)
        },
        log: e.format_diagnostic(),
        kind: if e.kind == NixErrorKind::NetworkInconclusive {
            EvalFailureKind::Network
        } else {
            EvalFailureKind::LocalModule
        },
    })?;

    // 4. Discover managed packages (with baseline fallback if a newly broken package broke discovery).
    progress.status(format!(
        "Discovering managed packages for '{}'...",
        target.name
    ));
    let packages = match discover_packages(wt, target, &policy) {
        Ok(pkgs) => pkgs,
        Err(e) if e.kind == NixErrorKind::NetworkInconclusive => {
            return Err(EvalDiag {
                headline: format!("network error during package discovery: {}", e.summary),
                log: e.format_diagnostic(),
                kind: EvalFailureKind::Network,
            });
        }
        Err(cand_err) => {
            // Try baseline discovery so a newly broken package can still be caught & isolated.
            match discover_from_baseline_commit(repo, config, target, &policy, base_head) {
                Ok(base_pkgs) if !base_pkgs.is_empty() => {
                    probe_baseline_packages_in_candidate(wt, target, &base_pkgs)
                }
                _ => {
                    return Err(EvalDiag {
                        headline: format!(
                            "local module error during package discovery: {}",
                            cand_err.summary
                        ),
                        log: cand_err.format_diagnostic(),
                        kind: EvalFailureKind::LocalModule,
                    });
                }
            }
        }
    };

    if !policy.fallback.enable || packages.is_empty() {
        return Ok(CandidateEvalResult {
            policy,
            packages,
            selected_overrides: BTreeMap::new(),
            planned_local_builds: Vec::new(),
        });
    }

    let candidate_primary_rev = candidate_flake_lock.root_input_rev(&policy.inputs.primary);

    // 5. Single batched dry-run for all evaluable packages on the primary channel.
    progress.status(format!(
        "Querying binary cache for {} managed package(s)...",
        packages.len()
    ));
    let mut batch_installables = Vec::new();
    for pkg in &packages {
        if pkg.eval_ok {
            let inst = target
                .target_type
                .pkg_installable(&target.attr, target.pkgs_attr.as_deref(), &pkg.check_attr)
                .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;
            batch_installables.push(inst);
        }
    }

    let batch_plan = nixops::dry_run_installables(wt.path(), &batch_installables).map_err(|e| {
        EvalDiag {
            headline: if e.kind == NixErrorKind::NetworkInconclusive {
                format!("network error querying binary cache: {}", e.summary)
            } else {
                format!("dry-run failed on primary channel: {}", e.summary)
            },
            log: e.format_diagnostic(),
            kind: if e.kind == NixErrorKind::NetworkInconclusive {
                EvalFailureKind::Network
            } else {
                EvalFailureKind::Other
            },
        }
    })?;

    let non_trivial_batch = nixops::filter_non_trivial_drvs(&batch_plan.will_be_built);
    if verbose {
        eprintln!(
            "[nfu] batch dry-run: {} total drv(s), {} non-trivial drv(s), {} path(s) to fetch",
            batch_plan.will_be_built.len(),
            non_trivial_batch.len(),
            batch_plan.will_be_fetched.len()
        );
    }
    let raw_built_set: BTreeSet<String> = batch_plan.will_be_built.iter().cloned().collect();
    let has_non_trivial_builds = !non_trivial_batch.is_empty();
    let any_direct_drv_match = packages
        .iter()
        .any(|p| p.eval_ok && !p.drv_path.is_empty() && raw_built_set.contains(&p.drv_path));
    let force_individual_probe = has_non_trivial_builds && !any_direct_drv_match;

    // 6. Per-package 4-step selection waterfall.
    let mut selected_overrides: BTreeMap<String, OverrideEntry> = BTreeMap::new();
    let mut planned_local_builds: Vec<String> = Vec::new();

    for pkg in &packages {
        check_interrupted().map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))?;

        let inst = target
            .target_type
            .pkg_installable(&target.attr, target.pkgs_attr.as_deref(), &pkg.check_attr)
            .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;

        let primary_needs_probe = !pkg.eval_ok
            || force_individual_probe
            || (has_non_trivial_builds
                && !pkg.drv_path.is_empty()
                && raw_built_set.contains(&pkg.drv_path))
            || policy.fallback.remote_cache_check;

        if !primary_needs_probe {
            // Fast path: 0 local builds in batched dry-run -> approved on primary!
            continue;
        }

        // Ensure worktree nfu.lock has NO override for this package while probing primary.
        set_single_probe_override(
            wt,
            &config.lock_file,
            &wt_nfu_lock,
            &target.name,
            config.is_multi_target(),
            None,
        )?;

        let primary_outcome = if !pkg.eval_ok {
            ProbeOutcome::Failed {
                reason: OverrideReason::EvalFailure,
                detail: format!("primary ({}) failed evaluation", policy.inputs.primary),
                log: format!("Package '{}' failed evaluation on primary channel.\n", pkg.attr),
            }
        } else {
            probe_package_candidate(
                wt.path(),
                &inst,
                pkg,
                &policy,
                &policy.inputs.primary,
                dry_run_only,
                verbose,
            )?
        };

        let (primary_reason, primary_detail, mut failure_log) = match primary_outcome {
            ProbeOutcome::Passed => continue,
            ProbeOutcome::PlannedLocalBuild => {
                planned_local_builds.push(pkg.attr.clone());
                continue;
            }
            ProbeOutcome::Failed {
                reason,
                detail,
                log,
            } => {
                progress.status(format!("Probing fallback for '{}' ({})...", pkg.attr, detail));
                (reason, detail, log)
            }
        };

        // Fallback Step 3: Stable input
        let mut stable_detail_opt: Option<String> = None;
        if policy.fallback.allow_stable {
            if let Some(stable_input) = &policy.inputs.stable {
                let probe_entry = OverrideEntry {
                    source: OverrideSource::Input {
                        input: stable_input.clone(),
                    },
                    reason: primary_reason.clone(),
                    detail: primary_detail.clone(),
                    candidate_nixpkgs_rev: candidate_primary_rev.clone(),
                };
                set_single_probe_override(
                    wt,
                    &config.lock_file,
                    &wt_nfu_lock,
                    &target.name,
                    config.is_multi_target(),
                    Some((pkg.attr.clone(), probe_entry.clone())),
                )?;

                match probe_package_candidate(
                    wt.path(),
                    &inst,
                    pkg,
                    &policy,
                    stable_input,
                    dry_run_only,
                    verbose,
                )? {
                    ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild => {
                        if verbose {
                            eprintln!("[nfu]   -> '{}' resolved via {}", pkg.attr, stable_input);
                        }
                        selected_overrides.insert(pkg.attr.clone(), probe_entry);
                        continue;
                    }
                    ProbeOutcome::Failed { detail, log, .. } => {
                        if verbose {
                            eprintln!("[nfu]   -> '{}' failed on {}: {}", pkg.attr, stable_input, detail);
                        }
                        stable_detail_opt = Some(detail);
                        failure_log.push_str(&log);
                    }
                }
            }
        }

        // Fallback Step 4: Last-known-good primary nixpkgs revision for this specific package
        if policy.fallback.allow_last_known_good {
            let lkg = history
                .last_working_primary(&target.name, &pkg.attr)
                .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))?;

            if let Some(lkg_rec) = lkg {
                let combined_detail = match &stable_detail_opt {
                    Some(sd) => format!("{}; {}", primary_detail, sd),
                    None => primary_detail.clone(),
                };
                let probe_entry = OverrideEntry {
                    source: OverrideSource::LastKnownGood {
                        locked: lkg_rec.locked.clone(),
                        approved_commit: Some(lkg_rec.approved_commit.clone()),
                    },
                    reason: primary_reason.clone(),
                    detail: combined_detail,
                    candidate_nixpkgs_rev: candidate_primary_rev.clone(),
                };
                set_single_probe_override(
                    wt,
                    &config.lock_file,
                    &wt_nfu_lock,
                    &target.name,
                    config.is_multi_target(),
                    Some((pkg.attr.clone(), probe_entry.clone())),
                )?;

                match probe_package_candidate(
                    wt.path(),
                    &inst,
                    pkg,
                    &policy,
                    &format!("last-known-good ({})", lkg_rec.locked.short_rev()),
                    dry_run_only,
                    verbose,
                )? {
                    ProbeOutcome::Passed | ProbeOutcome::PlannedLocalBuild => {
                        if verbose {
                            eprintln!(
                                "[nfu]   -> '{}' resolved via last-known-good ({})",
                                pkg.attr,
                                lkg_rec.locked.short_rev()
                            );
                        }
                        selected_overrides.insert(pkg.attr.clone(), probe_entry);
                        continue;
                    }
                    ProbeOutcome::Failed { detail, log, .. } => {
                        failure_log.push_str(&log);
                        return Err(EvalDiag {
                            headline: format!(
                                "package '{}' failed across all sources (primary, stable, and last-known-good {}): {}",
                                pkg.attr,
                                lkg_rec.locked.short_rev(),
                                detail
                            ),
                            log: failure_log,
                            kind: EvalFailureKind::Other,
                        });
                    }
                }
            }
        }

        let stable_note = stable_detail_opt
            .map(|d| format!("; {}", d))
            .unwrap_or_default();
        return Err(EvalDiag {
            headline: format!(
                "package '{}' failed ({}{}) and no validated last-known-good primary revision is available",
                pkg.attr, primary_detail, stable_note
            ),
            log: failure_log,
            kind: EvalFailureKind::Other,
        });
    }

    // Write final minimal overrides into the worktree nfu.lock before Step 4 full validation.
    wt_nfu_lock.set_overrides_for_target(
        &target.name,
        config.is_multi_target(),
        selected_overrides.clone(),
    );
    write_worktree_nfu_lock(wt, &config.lock_file, &wt_nfu_lock)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))?;

    Ok(CandidateEvalResult {
        policy,
        packages,
        selected_overrides,
        planned_local_builds,
    })
}

enum ProbeOutcome {
    Passed,
    PlannedLocalBuild,
    Failed {
        reason: OverrideReason,
        detail: String,
        log: String,
    },
}

fn probe_package_candidate(
    wt_path: &Path,
    installable: &str,
    pkg: &ManagedPackage,
    policy: &EffectivePolicy,
    source_label: &str,
    dry_run_only: bool,
    verbose: bool,
) -> std::result::Result<ProbeOutcome, EvalDiag> {
    let dry_res = nixops::dry_run_installables(wt_path, &[installable.to_string()]);
    let plan = match dry_res {
        Ok(p) => p,
        Err(e) if e.kind == NixErrorKind::NetworkInconclusive => {
            return Err(EvalDiag {
                headline: format!(
                    "inconclusive network error querying cache for '{}' ({}): {}",
                    pkg.attr, source_label, e.summary
                ),
                log: e.format_diagnostic(),
                kind: EvalFailureKind::Network,
            });
        }
        Err(e) => {
            return Ok(ProbeOutcome::Failed {
                reason: OverrideReason::EvalFailure,
                detail: format!("{} failed evaluation ({})", source_label, e.summary),
                log: e.format_diagnostic(),
            });
        }
    };

    let non_trivial_builds = nixops::filter_non_trivial_drvs(&plan.will_be_built);

    if non_trivial_builds.is_empty() {
        if policy.fallback.remote_cache_check {
            let caches = if policy.fallback.remote_caches.is_empty() {
                nixops::configured_substituters(wt_path)
            } else {
                policy.fallback.remote_caches.clone()
            };
            match nixops::remote_caches_have_closure(wt_path, installable, &caches) {
                Ok(true) => return Ok(ProbeOutcome::Passed),
                Ok(false) => {
                    return Ok(ProbeOutcome::Failed {
                        reason: OverrideReason::CacheMiss,
                        detail: format!(
                            "{} missing transitive closure on remote caches ({})",
                            source_label,
                            caches.join(", ")
                        ),
                        log: format!(
                            "Remote cache check failed for {} ({}) across [{}]\n",
                            installable,
                            source_label,
                            caches.join(", ")
                        ),
                    });
                }
                Err(e) if e.kind == NixErrorKind::NetworkInconclusive => {
                    return Err(EvalDiag {
                        headline: format!(
                            "network error checking remote cache for '{}': {}",
                            pkg.attr, e.summary
                        ),
                        log: e.format_diagnostic(),
                        kind: EvalFailureKind::Network,
                    });
                }
                Err(e) => {
                    return Ok(ProbeOutcome::Failed {
                        reason: OverrideReason::EvalFailure,
                        detail: format!("{} remote cache query failed ({})", source_label, e.summary),
                        log: e.format_diagnostic(),
                    });
                }
            }
        }
        return Ok(ProbeOutcome::Passed);
    }

    // Non-trivial derivations need to be built locally.
    let must_have_binary = policy.fallback.prefer_binary_cache && !pkg.allow_local_build;
    if must_have_binary {
        let drvs = nixops::drv_short_names(&non_trivial_builds, 4);
        return Ok(ProbeOutcome::Failed {
            reason: OverrideReason::CacheMiss,
            detail: format!("{} requires local build ({})", source_label, drvs),
            log: format!(
                "Cache miss for {} ({}):\n{}\n",
                installable, source_label, plan.raw_stderr
            ),
        });
    }

    // In `nfu plan` (dry-run), skip downloading/compiling large unfree packages locally.
    if dry_run_only {
        return Ok(ProbeOutcome::PlannedLocalBuild);
    }

    // Local build is permitted: actually build it with --no-link to prove it succeeds!
    if verbose {
        eprintln!(
            "[nfu] Building '{}' ({}) locally (allowLocalBuild = true)...",
            pkg.attr, source_label
        );
    }
    match nixops::build_no_link(
        wt_path,
        installable,
        policy.build_command.as_deref(),
        verbose,
    ) {
        Ok(()) => Ok(ProbeOutcome::Passed),
        Err(e) if e.kind == NixErrorKind::NetworkInconclusive => Err(EvalDiag {
            headline: format!(
                "network error building '{}' ({}): {}",
                pkg.attr, source_label, e.summary
            ),
            log: e.format_diagnostic(),
            kind: EvalFailureKind::Network,
        }),
        Err(e) => Ok(ProbeOutcome::Failed {
            reason: OverrideReason::BuildFailure,
            detail: format!("{} local build failed ({})", source_label, e.summary),
            log: e.format_diagnostic(),
        }),
    }
}

fn set_single_probe_override(
    wt: &WorktreeGuard,
    lock_file: &str,
    base_lock: &NfuLock,
    target_name: &str,
    multi_target: bool,
    single: Option<(String, OverrideEntry)>,
) -> std::result::Result<(), EvalDiag> {
    let mut temp_lock = base_lock.clone();
    let mut map = BTreeMap::new();
    if let Some((k, v)) = single {
        map.insert(k, v);
    }
    temp_lock.set_overrides_for_target(target_name, multi_target, map);
    write_worktree_nfu_lock(wt, lock_file, &temp_lock)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))
}

fn write_worktree_nfu_lock(
    wt: &WorktreeGuard,
    lock_file: &str,
    lock: &NfuLock,
) -> Result<()> {
    atomic_write_file(&wt.path().join(lock_file), &lock.to_pretty_string())?;
    wt.ensure_tracked_in_worktree(lock_file)?;
    Ok(())
}

fn resolve_effective_policy(
    wt: &WorktreeGuard,
    config: &RepoConfig,
    target: &TargetConfig,
) -> std::result::Result<EffectivePolicy, NixError> {
    if let Some(spec_json) = nixops::try_eval_module_spec(wt.path(), target)? {
        EffectivePolicy::from_nix_spec(&spec_json, config).map_err(|e| {
            let msg = e.to_string();
            NixError {
                kind: NixErrorKind::EvalOrBuildFailure,
                command: "parse programs.nfu._internal.spec".to_string(),
                exit_code: Some(0),
                stdout: spec_json.to_string(),
                stderr: msg.clone(),
                summary: msg,
            }
        })
    } else {
        Ok(config.fallback_policy())
    }
}

fn discover_packages(
    wt: &WorktreeGuard,
    target: &TargetConfig,
    policy: &EffectivePolicy,
) -> std::result::Result<Vec<ManagedPackage>, NixError> {
    if policy.from_nix_module && target.target_type.supports_module_discovery() {
        nixops::discover_packages_via_module(wt.path(), target)
    } else if policy.packages.mode == PackageMode::Auto {
        if target.target_type.supports_module_discovery() {
            nixops::discover_packages_auto_standalone(
                wt.path(),
                target,
                &policy.inputs.primary,
                &policy.packages,
            )
        } else {
            Err(NixError {
                kind: NixErrorKind::EvalOrBuildFailure,
                command: "discover_packages".to_string(),
                exit_code: None,
                stdout: String::new(),
                stderr: "packages.mode = \"auto\" is only supported for nixos, darwin, and home-manager targets; set mode = \"explicit\" with packages.include for flake-attr targets".to_string(),
                summary: "packages.mode = \"auto\" is not supported for flake-attr targets".to_string(),
            })
        }
    } else {
        nixops::resolve_explicit_packages(wt.path(), target, &policy.packages)
    }
}

fn append_empty_packages_warning(eval: &CandidateEvalResult, notes: &mut Vec<String>) {
    if eval.policy.fallback.enable && eval.packages.is_empty() {
        match eval.policy.packages.mode {
            PackageMode::Explicit => notes.push(
                "Warning: packages.mode = \"explicit\" has an empty include list; no packages are managed for fallback. Add package names to [packages].include in nfu.toml (or switch to mode = \"auto\")."
                    .to_string(),
            ),
            PackageMode::Auto => notes.push(
                "Warning: automatic package discovery found 0 independent user applications for this target."
                    .to_string(),
            ),
        }
    }
}

fn discover_from_baseline_commit(
    repo: &RepoContext,
    config: &RepoConfig,
    target: &TargetConfig,
    policy: &EffectivePolicy,
    base_head: &str,
) -> Result<Vec<ManagedPackage>> {
    let base_wt = repo.create_worktree(base_head)?;
    let base_policy = resolve_effective_policy(&base_wt, config, target)
        .unwrap_or_else(|_| policy.clone());
    Ok(discover_packages(&base_wt, target, &base_policy)?)
}

fn probe_baseline_packages_in_candidate(
    wt: &WorktreeGuard,
    target: &TargetConfig,
    base_pkgs: &[ManagedPackage],
) -> Vec<ManagedPackage> {
    let mut out = Vec::with_capacity(base_pkgs.len());
    for p in base_pkgs {
        let mut next = p.clone();
        if let Ok(inst) = target.target_type.pkg_installable(
            &target.attr,
            target.pkgs_attr.as_deref(),
            &p.check_attr,
        ) {
            let drv_attr = format!("{}.drvPath", inst);
            match nixops::eval_raw(wt.path(), &drv_attr) {
                Ok(drv) => {
                    next.eval_ok = true;
                    next.drv_path = drv;
                }
                Err(_) => {
                    next.eval_ok = false;
                    next.drv_path = String::new();
                }
            }
        }
        out.push(next);
    }
    out
}

fn run_full_validation(
    wt: &WorktreeGuard,
    target: &TargetConfig,
    build_command: Option<&[String]>,
    verbose: bool,
) -> std::result::Result<(), NixError> {
    if target.checks {
        nixops::flake_check(wt.path(), verbose)?;
    }
    let build_inst = target.target_type.build_installable(&target.attr);
    nixops::build_no_link(wt.path(), &build_inst, build_command, verbose)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn promote_validated_result(
    repo: &RepoContext,
    config: &RepoConfig,
    target: &TargetConfig,
    history: &HistoryStore,
    snapshot: &BaseSnapshot,
    old_nfu_lock: &NfuLock,
    old_overrides: &BTreeMap<String, OverrideEntry>,
    cand_flake_lock_bytes: &str,
    cand_flake_lock: &FlakeLock,
    eval: &CandidateEvalResult,
    input_diffs: Vec<InputDiff>,
    no_commit: bool,
    has_unrelated_dirty: bool,
    action: &str,
    notes: Vec<String>,
) -> Result<RunReport> {
    let mut notes = notes;
    append_empty_packages_warning(eval, &mut notes);

    let cur_flake_bytes = fs::read_to_string(repo.root.join("flake.lock")).unwrap_or_default();
    let flake_lock_changed = cur_flake_bytes != cand_flake_lock_bytes;
    let flake_lock_will_commit = flake_lock_changed || repo.is_file_dirty("flake.lock")?;
    let overrides_semantically_changed =
        !NfuLock::semantic_overrides_eq(old_overrides, &eval.selected_overrides);

    // Avoid churn on nfu.lock when neither flake.lock nor semantic override decisions changed.
    let mut new_nfu_lock = old_nfu_lock.clone();
    let nfu_lock_path = repo.root.join(&config.lock_file);
    let nfu_lock_missing = !nfu_lock_path.exists();
    let should_write_nfu_lock =
        flake_lock_will_commit || overrides_semantically_changed || nfu_lock_missing;

    if should_write_nfu_lock {
        new_nfu_lock.set_overrides_for_target(
            &target.name,
            config.is_multi_target(),
            eval.selected_overrides.clone(),
        );
    }
    let new_nfu_lock_bytes = new_nfu_lock.to_pretty_string();
    let cur_nfu_bytes = fs::read_to_string(&nfu_lock_path).unwrap_or_default();
    let nfu_lock_changed = should_write_nfu_lock && cur_nfu_bytes != new_nfu_lock_bytes;

    let transitions = diff_transitions(old_overrides, &eval.selected_overrides);

    let mut promoted = false;
    let mut files_to_commit: Vec<&str> = Vec::new();
    if flake_lock_changed {
        atomic_write_file(&repo.root.join("flake.lock"), cand_flake_lock_bytes)?;
        promoted = true;
    }
    if nfu_lock_changed {
        atomic_write_file(&nfu_lock_path, &new_nfu_lock_bytes)?;
        promoted = true;
    }

    // In `retry`, flake.lock may already have been dirty before promotion; check git dirty state too.
    let flake_lock_dirty_for_commit = flake_lock_changed || repo.is_file_dirty("flake.lock")?;
    let nfu_lock_dirty_for_commit =
        nfu_lock_changed || !repo.is_tracked(&config.lock_file) || repo.is_file_dirty(&config.lock_file)?;
    if flake_lock_dirty_for_commit {
        files_to_commit.push("flake.lock");
    }
    if nfu_lock_dirty_for_commit {
        files_to_commit.push(config.lock_file.as_str());
    }

    let mut committed_sha = None;
    let mut validated_ref_updated = false;

    if no_commit || has_unrelated_dirty {
        if no_commit {
            notes.push(format!(
                "--no-commit: validated ref ({}) was left unchanged.",
                RepoContext::validated_ref_name(&target.name)
            ));
        }
    } else if !files_to_commit.is_empty() {
        let msg = if flake_lock_dirty_for_commit {
            UPDATE_INPUTS_COMMIT_MSG
        } else {
            UPDATE_OVERRIDES_COMMIT_MSG
        };
        let sha = repo.stage_and_commit(&files_to_commit, msg)?;
        repo.update_validated_ref(&target.name, &sha)?;
        if let Ok(primary_locked) = cand_flake_lock.root_input_locked(&eval.policy.inputs.primary) {
            let record = build_history_record(
                &target.name,
                &sha,
                &eval.policy.inputs.primary,
                primary_locked,
                &eval.packages,
                &eval.selected_overrides,
            );
            history.append(&record)?;
        }
        committed_sha = Some(sha);
        validated_ref_updated = true;
    } else {
        // Nothing changed in files, but full validation succeeded for HEAD.
        if repo.get_validated_commit(&target.name).as_deref() != Some(snapshot.head_sha.as_str()) {
            repo.update_validated_ref(&target.name, &snapshot.head_sha)?;
            if let Ok(primary_locked) =
                cand_flake_lock.root_input_locked(&eval.policy.inputs.primary)
            {
                let record = build_history_record(
                    &target.name,
                    &snapshot.head_sha,
                    &eval.policy.inputs.primary,
                    primary_locked,
                    &eval.packages,
                    &eval.selected_overrides,
                );
                history.append(&record)?;
            }
            validated_ref_updated = true;
        }
        notes.push("No lock or override changes to commit.".to_string());
    }

    Ok(RunReport {
        action: action.to_string(),
        target: target.name.clone(),
        input_diffs,
        transitions,
        active_overrides: eval.selected_overrides.clone(),
        flake_lock_changed: flake_lock_dirty_for_commit,
        nfu_lock_changed: nfu_lock_dirty_for_commit,
        promoted: promoted || committed_sha.is_some(),
        committed_sha,
        validated_ref_updated,
        notes,
    })
}

fn build_history_record(
    target: &str,
    commit: &str,
    primary_input: &str,
    primary_locked: LockedSource,
    packages: &[ManagedPackage],
    overrides: &BTreeMap<String, OverrideEntry>,
) -> ApprovedBuildRecord {
    let mut pkg_map = BTreeMap::new();
    for p in packages {
        let entry = match overrides.get(&p.attr) {
            None => PackageHistoryEntry {
                source: "primary".to_string(),
                version: p.version.clone(),
                input: Some(primary_input.to_string()),
                rev: primary_locked.rev().map(|s| s.to_string()),
            },
            Some(ov) => match &ov.source {
                OverrideSource::Input { input } => PackageHistoryEntry {
                    source: "input".to_string(),
                    version: p.version.clone(),
                    input: Some(input.clone()),
                    rev: None,
                },
                OverrideSource::LastKnownGood { locked, .. } => PackageHistoryEntry {
                    source: "last-known-good".to_string(),
                    version: p.version.clone(),
                    input: None,
                    rev: locked.rev().map(|s| s.to_string()),
                },
            },
        };
        pkg_map.insert(p.attr.clone(), entry);
    }
    ApprovedBuildRecord {
        schema_version: 1,
        validated_at: now_utc_iso8601(),
        target: target.to_string(),
        commit: commit.to_string(),
        primary_input: primary_input.to_string(),
        primary_locked,
        packages: pkg_map,
    }
}

fn compute_input_diffs(old: &FlakeLock, new: &FlakeLock) -> Vec<InputDiff> {
    let mut names = BTreeSet::new();
    for n in old.root_input_names() {
        names.insert(n);
    }
    for n in new.root_input_names() {
        names.insert(n);
    }
    let mut diffs = Vec::new();
    for name in names {
        let old_rev = old
            .root_input_locked(&name)
            .ok()
            .map(|l| l.short_rev().to_string())
            .unwrap_or_else(|| "-".to_string());
        let new_rev = new
            .root_input_locked(&name)
            .ok()
            .map(|l| l.short_rev().to_string())
            .unwrap_or_else(|| "-".to_string());
        if old_rev != new_rev {
            diffs.push(InputDiff {
                name,
                old_rev,
                new_rev,
            });
        }
    }
    diffs
}

fn ensure_flake_lock_present(repo: &RepoContext) -> Result<()> {
    if !repo.root.join("flake.lock").exists() {
        return Err(NfuError::Lockfile(format!(
            "flake.lock not found in '{}'",
            repo.root.display()
        )));
    }
    Ok(())
}

fn record_failure_msg(
    history: &HistoryStore,
    action: &str,
    target: &str,
    headline: &str,
    details: &str,
) -> String {
    let content = format!(
        "Timestamp: {}\nAction: {}\nTarget: {}\nSummary: {}\n\n{}\n",
        now_utc_iso8601(),
        action,
        target,
        headline,
        details
    );
    match history.write_failure_log(&content) {
        Ok(path) => format!(
            "{}\nDiagnostic log preserved at: {}",
            headline,
            path.display()
        ),
        Err(_) => headline.to_string(),
    }
}

fn record_failure(
    history: &HistoryStore,
    action: &str,
    target: &str,
    headline: &str,
    details: &str,
) -> NfuError {
    NfuError::Engine(record_failure_msg(history, action, target, headline, details))
}

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}
