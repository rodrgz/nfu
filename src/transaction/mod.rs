mod build;
mod init;
mod plan;
mod promote;
mod rollback;
mod status;
#[cfg(test)]
mod tests;
mod update;
pub(crate) mod workspace;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::history::{HistoryError, HistoryLedgerPort};
use crate::lockfile::{
    FlakeLock, LockedSource, LockfileError, NFU_LOCK_FILE, NfuLock, OverrideEntry,
    OverrideTransition,
};
use crate::policy::{
    CacheUrl, PackageMode, PolicyError, PolicySource, RepoConfig, TargetConfig, TargetType,
};
use crate::resolution::{
    CandidateEvalResult, EvalDiag, EvaluationContext, NixFailure, NixFailureKind, NixToolchainPort,
    ReleaseArchivePort, TargetedReprobeResult, discover_packages, evaluate_candidate_in_worktree,
    reprobe_cached_overrides_in_worktree, resolve_effective_policy,
};
use crate::shared::failure::FailureKind;
use crate::shared::observer::{RunEvent, RunObserverPort};
use crate::shared::time::now_utc_iso8601;

use self::workspace::{DiagnosticStorePort, GitWorkspacePort, WorktreeHandle};

type Result<T> = std::result::Result<T, TransactionError>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum TransactionError {
    #[error(transparent)]
    Workspace(#[from] workspace::GitError),
    #[error(transparent)]
    Policy(#[from] PolicyError),
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
    #[error("{path}: {source}")]
    LockfileFile {
        path: PathBuf,
        #[source]
        source: LockfileError,
    },
    #[error("{path}: {source}\n{}", mismatch_advice(.path))]
    UnreadableLock {
        path: PathBuf,
        #[source]
        source: LockfileError,
    },
    #[error(transparent)]
    History(#[from] HistoryError),
    #[error("could not serialize update preview: {0}")]
    PreviewSerialization(#[from] serde_json::Error),
    #[error("operation interrupted by signal; temporary state cleaned up")]
    Interrupted,
    #[error("{message}{}", log_note(.log_path.as_deref()))]
    Failed {
        kind: FailureKind,
        message: String,
        log_path: Option<PathBuf>,
    },
    #[error("{write_error}\nfailed to restore '{}': {restore_error}", path.display())]
    RestoreFile {
        path: PathBuf,
        #[source]
        write_error: workspace::GitError,
        restore_error: Box<workspace::GitError>,
    },
    #[error(
        "{write_error}\n'{}' was modified concurrently after write; preserved the external edit instead of overwriting it",
        path.display()
    )]
    ConcurrentFileRecovery {
        path: PathBuf,
        #[source]
        write_error: workspace::GitError,
    },
}

fn log_note(log_path: Option<&Path>) -> String {
    log_path.map_or_else(String::new, |path| {
        format!("\nDiagnostic log preserved at: {}", path.display())
    })
}

/// The ways out of an override lock that this version can't read. nfu never
/// rewrites one by itself.
fn mismatch_advice(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\'', r"'\''");
    format!(
        "This file does not match this version of nfu. Either update the flake's `nfu` input \
         (nix flake update nfu), or recreate the lock, which drops its overrides until the next \
         update:\n  echo '{{\"targets\":{{}},\"version\":1}}' > '{path}' && nfu update"
    )
}

fn git_diag(error: workspace::GitError) -> EvalDiag {
    let kind = error.kind();
    EvalDiag::from_error(error, kind)
}

impl TransactionError {
    /// A failure that no other kind describes.
    fn failure(message: impl Into<String>) -> Self {
        Self::Failed {
            kind: FailureKind::Failure,
            message: message.into(),
            log_path: None,
        }
    }

    pub(crate) fn kind(&self) -> FailureKind {
        match self {
            Self::Workspace(error) => error.kind(),
            Self::History(error) => error.kind(),
            Self::Policy(_)
            | Self::Lockfile(_)
            | Self::LockfileFile { .. }
            | Self::UnreadableLock { .. }
            | Self::PreviewSerialization(_)
            // Someone else edited the file.
            | Self::ConcurrentFileRecovery { .. } => FailureKind::Failure,
            Self::Interrupted => FailureKind::Interrupted,
            Self::Failed { kind, .. } => *kind,
            Self::RestoreFile { write_error, .. } => write_error.kind(),
        }
    }

    /// The text of the error, without the note about the diagnostic log.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Failed { message, .. } => message.clone(),
            other => other.to_string(),
        }
    }

    pub(crate) fn log_path(&self) -> Option<&Path> {
        match self {
            Self::Failed { log_path, .. } => log_path.as_deref(),
            _ => None,
        }
    }

    /// The same kind and log, described by `message`.
    fn reworded(&self, message: String) -> Self {
        Self::Failed {
            kind: self.kind(),
            message,
            log_path: self.log_path().map(Path::to_path_buf),
        }
    }
}

pub(crate) struct TransactionDeps<'a, G> {
    pub(crate) repo: &'a G,
    pub(crate) nix: &'a dyn NixToolchainPort,
    pub(crate) releases: &'a dyn ReleaseArchivePort,
    pub(crate) history: &'a mut dyn HistoryLedgerPort,
    pub(crate) observer: &'a dyn RunObserverPort,
    pub(crate) diagnostics: &'a dyn DiagnosticStorePort,
}

#[derive(Debug, Clone)]
pub(crate) struct InitOptions {
    pub(crate) target: Option<String>,
    pub(crate) attr: Option<String>,
    pub(crate) pkgs_attr: Option<String>,
    pub(crate) mode: Option<PackageMode>,
    pub(crate) force: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct UpdateOptions {
    pub(crate) target: Option<String>,
    pub(crate) inputs: Vec<String>,
    pub(crate) locked: bool,
    pub(crate) dry_run: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct BuildOptions {
    pub(crate) target: Option<String>,
    pub(crate) out_link: Option<PathBuf>,
    pub(crate) verbose: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct StatusOptions {
    pub(crate) target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RollbackMode {
    All,
    Input(String),
}

#[derive(Debug, Clone)]
pub(crate) struct RollbackOptions {
    pub(crate) mode: RollbackMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RunAction {
    Update,
    Build,
}

impl RunAction {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Update => "update",
            Self::Build => "build",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RunPhase {
    Preview,
    Prepared,
    Validated,
}

impl RunPhase {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Preview => "preview",
            Self::Prepared => "prepared",
            Self::Validated => "validated",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum LockPairStatus {
    Missing,
    Pending,
    Validated,
    /// Validated for this target, and the source changed later.
    SourceChanged,
    /// Nix could not read the configuration, so nothing was compared.
    Unknown,
}

impl LockPairStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Pending => "pending",
            Self::Validated => "validated",
            Self::SourceChanged => "source-changed",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for RunAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RollbackOutcomeMode {
    Noop,
    Uncommitted,
    PreviousLock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InputDiff {
    pub(crate) name: String,
    pub(crate) old_rev: String,
    pub(crate) new_rev: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunReport {
    pub(crate) action: RunAction,
    pub(crate) phase: RunPhase,
    pub(crate) input_diffs: Vec<InputDiff>,
    pub(crate) flake_lock_changed: bool,
    pub(crate) nfu_lock_changed: bool,
    pub(crate) preview_reused: bool,
    /// Notes about the whole run.
    pub(crate) notes: Vec<String>,
    /// The targets that were rechecked.
    pub(crate) targets: BTreeMap<String, TargetReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TargetReport {
    pub(crate) transitions: Vec<OverrideTransition>,
    pub(crate) active_overrides: BTreeMap<String, OverrideEntry>,
    pub(crate) planned_local_builds: Vec<String>,
    pub(crate) notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BuildReport {
    pub(crate) action: RunAction,
    pub(crate) phase: RunPhase,
    pub(crate) target: String,
    pub(crate) out_paths: Vec<String>,
    pub(crate) out_links: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StatusReport {
    pub(crate) lock_present: bool,
    pub(crate) lock_pair_status: LockPairStatus,
    pub(crate) target: String,
    pub(crate) last_successful_build: Option<String>,
    #[serde(rename = "overrides")]
    pub(crate) active_overrides: BTreeMap<String, OverrideEntry>,
    pub(crate) active_count: usize,
    pub(crate) last_failure_log: Option<String>,
    /// Why Nix could not evaluate the `nfu` output.
    pub(crate) configuration_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitReport {
    pub(crate) discovery_warning: Option<String>,
    pub(crate) created_lock: bool,
    #[serde(rename = "target")]
    pub(crate) detected_target: String,
    #[serde(rename = "type")]
    pub(crate) detected_type: TargetType,
    #[serde(rename = "attr")]
    pub(crate) detected_attr: String,
    pub(crate) primary_input: String,
    pub(crate) secondary_input: Option<String>,
    /// The targets of the `nfu` output, when the flake already has a valid one.
    pub(crate) configured_targets: Option<Vec<String>>,
    #[serde(skip)]
    pub(crate) snippet: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RollbackReport {
    pub(crate) mode: RollbackOutcomeMode,
    pub(crate) message: String,
}

struct Candidate<'a> {
    target: &'a TargetConfig,
    flake_lock: &'a FlakeLock,
    base_head: &'a str,
    base_locks: &'a CheckoutLocks,
}

pub(super) struct CheckoutLocks {
    pub(super) flake: Option<String>,
    pub(super) nfu: Option<String>,
}

impl CheckoutLocks {
    pub(super) fn read_snapshot<G: GitWorkspacePort>(
        repo: &G,
        snapshot: &G::Snapshot,
    ) -> Result<Self> {
        let locks = Self::read(repo)?;
        repo.verify_snapshot_contents(snapshot, locks.flake.as_deref(), locks.nfu.as_deref())?;
        Ok(locks)
    }

    pub(super) fn read(repo: &impl GitWorkspacePort) -> Result<Self> {
        workspace::check_repo_lock_paths(repo)?;
        Ok(Self {
            flake: repo.read_file(&repo.root().join("flake.lock"))?,
            nfu: repo.read_file(&repo.root().join(NFU_LOCK_FILE))?,
        })
    }

    pub(super) fn parse_flake(&self, path: &Path) -> Result<Option<FlakeLock>> {
        self.flake
            .as_deref()
            .map(|raw| parse_flake_lock(raw, path))
            .transpose()
    }

    pub(super) fn parse_nfu(&self, path: &Path) -> Result<NfuLock> {
        parse_nfu_lock(self.nfu.as_deref(), path)
    }
}

fn parse_flake_lock(raw: &str, path: &Path) -> Result<FlakeLock> {
    raw.parse::<FlakeLock>()
        .and_then(|lock| lock.validate_graph().map(|()| lock))
        .map_err(|source| TransactionError::LockfileFile {
            path: path.to_path_buf(),
            source,
        })
}

fn parse_nfu_lock(raw: Option<&str>, path: &Path) -> Result<NfuLock> {
    raw.map_or_else(|| Ok(NfuLock::empty()), str::parse)
        .map_err(|source| TransactionError::UnreadableLock {
            path: path.to_path_buf(),
            source,
        })
}

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    fn prepare_working_tree_worktree(
        &self,
        base_head: &str,
        locks: &CheckoutLocks,
    ) -> Result<G::Worktree> {
        let wt = self.repo.create_worktree(base_head)?;
        self.repo.copy_tracked_files(&wt)?;
        self.refuse_submodule_flake(wt.path())?;
        workspace::check_worktree_file_paths(&wt)?;
        for (relative, content) in [("flake.lock", &locks.flake), (NFU_LOCK_FILE, &locks.nfu)] {
            let path = wt.path().join(relative);
            let current = self.repo.read_file(&path)?;
            match content.as_deref() {
                Some(content) => {
                    if current.as_deref() != Some(content) {
                        self.repo.write_file(&path, content)?;
                    }
                    wt.ensure_tracked_in_worktree(relative)?;
                }
                None if current.is_some() => self.repo.remove_file(&path)?,
                None => {}
            }
        }
        Ok(wt)
    }

    /// Temporary worktrees do not check out submodules, so a flake that reads
    /// them would be evaluated against empty directories.
    fn refuse_submodule_flake(&self, worktree: &Path) -> Result<()> {
        if !self.repo.has_submodules()? {
            return Ok(());
        }
        match self.nix.flake_uses_submodules(worktree) {
            Ok(false) => Ok(()),
            Ok(true) => Err(TransactionError::failure(
                "flake.nix sets inputs.self.submodules = true, which nfu does not support: its temporary worktree does not check out submodules",
            )),
            Err(error) if error.kind == NixFailureKind::Interrupted => {
                Err(TransactionError::Interrupted)
            }
            Err(error) => Err(TransactionError::Failed {
                kind: error.kind.failure_kind(),
                message: format!(
                    "cannot read inputs.self.submodules from flake.nix: {}",
                    error.summary
                ),
                log_path: None,
            }),
        }
    }

    /// nfu.toml held the whole configuration. Ignoring one would silently drop
    /// its targets and its policy.
    fn refuse_nfu_toml(&self) -> Result<()> {
        let path = self.repo.root().join("nfu.toml");
        if !self.repo.entry_exists(&path) {
            return Ok(());
        }
        Err(TransactionError::failure(format!(
            "'{}' is no longer read. Move what it holds, then delete the file:\n\
             - targets go to the `nfu.targets` output of flake.nix, where `nfu.targets = nfu.lib.hosts self;` lists the hosts\n\
             - inputs, fallback, packages and build_command go to programs.nfu, or, for a target without the module, to its entry in nfu.targets\n\
             Names are camelCase there, as in pkgsAttr, buildCommand and allowLocalBuild. type and version have no replacement.\n\
             - nfu.lock is always at the repository root: if lock_file names another path, move that file there and change the lockFile of the module or overlay\n\
             - checks is now off by default for hosts and homes: set checks = true in the entry to keep them",
            path.display()
        )))
    }

    /// Reads the `nfu` output of the flake in `flake_dir`. The outer error is a
    /// flake that Nix could not evaluate, the inner one an output that is
    /// missing or wrong.
    fn read_config(&self, flake_dir: &Path) -> std::result::Result<Result<RepoConfig>, NixFailure> {
        let Some(output) = self.nix.flake_nfu_output(flake_dir)? else {
            return Ok(Err(TransactionError::failure(format!(
                "flake.nix in '{}' has no `nfu` output. Add `nfu.targets = nfu.lib.hosts self;` to its outputs, or run nfu init, which prints what to add. The current Git flake takes precedence over $FLAKE.",
                self.repo.root().display()
            ))));
        };
        Ok(RepoConfig::from_output(output).map_err(TransactionError::Policy))
    }

    /// `read_config` for a run that can't go on without it.
    fn load_config(
        &self,
        flake_dir: &Path,
        action: &str,
        target: &str,
        prefix: &str,
    ) -> Result<RepoConfig> {
        self.read_config(flake_dir)
            .map_err(|error| self.map_nix_failure(action, target, prefix, &error))?
    }

    fn read_required(&self, path: &Path) -> Result<String> {
        self.repo.read_file(path)?.ok_or_else(|| {
            TransactionError::failure(format!(
                "failed to read '{}': {}",
                path.display(),
                std::io::Error::from(std::io::ErrorKind::NotFound)
            ))
        })
    }

    fn load_flake_lock(&self, path: &Path) -> Result<FlakeLock> {
        parse_flake_lock(&self.read_required(path)?, path)
    }

    fn load_nfu_lock(&self, path: &Path) -> Result<NfuLock> {
        parse_nfu_lock(self.repo.read_file(path)?.as_deref(), path)
    }

    fn ensure_flake_lock_present(&self) -> Result<()> {
        if !self.repo.file_exists(&self.repo.root().join("flake.lock")) {
            return Err(TransactionError::failure(format!(
                "flake.lock not found in '{}'",
                self.repo.root().display()
            )));
        }
        Ok(())
    }

    fn evaluate_candidate(
        &self,
        worktree: &G::Worktree,
        candidate: &Candidate<'_>,
    ) -> std::result::Result<CandidateEvalResult, EvalDiag> {
        self.with_evaluation_context(worktree, candidate, |context| {
            evaluate_candidate_in_worktree(context)
        })
    }

    fn reprobe_cached_overrides(
        &self,
        worktree: &G::Worktree,
        candidate: &Candidate<'_>,
        policy: &crate::policy::EffectivePolicy,
        packages: &[crate::policy::ManagedPackage],
        active_overrides: &BTreeMap<String, OverrideEntry>,
        planned_local_builds: &[String],
    ) -> std::result::Result<TargetedReprobeResult, EvalDiag> {
        self.with_evaluation_context(worktree, candidate, |context| {
            reprobe_cached_overrides_in_worktree(
                context,
                policy,
                packages,
                active_overrides,
                planned_local_builds,
            )
        })
    }

    fn with_evaluation_context<T>(
        &self,
        worktree: &G::Worktree,
        candidate: &Candidate<'_>,
        run: impl FnOnce(&EvaluationContext<'_>) -> std::result::Result<T, EvalDiag>,
    ) -> std::result::Result<T, EvalDiag> {
        workspace::check_worktree_file_paths(worktree).map_err(git_diag)?;
        let worktree_lock_path = worktree.path().join(NFU_LOCK_FILE);
        let initial_raw = self.repo.read_file(&worktree_lock_path).map_err(git_diag)?;
        let worktree_lock = match initial_raw.as_deref() {
            Some(raw) => raw.parse::<NfuLock>().map_err(|source| {
                EvalDiag::from_error(
                    TransactionError::LockfileFile {
                        path: worktree_lock_path.clone(),
                        source,
                    },
                    FailureKind::Failure,
                )
            })?,
            None => NfuLock::empty(),
        };
        let last_written = std::cell::RefCell::new(initial_raw);
        let write_lock = |lock: &NfuLock| {
            lock.validate_paths(&candidate.target.name)
                .map_err(|err| EvalDiag::from_error(err, FailureKind::Failure))?;
            let serialized = lock
                .to_pretty_string()
                .map_err(|err| EvalDiag::from_error(err, FailureKind::Failure))?;
            if last_written.borrow().as_deref() == Some(serialized.as_str()) {
                return Ok(());
            }
            workspace::check_worktree_file_paths(worktree)
                .and_then(|()| self.repo.write_file(&worktree_lock_path, &serialized))
                .and_then(|()| worktree.ensure_tracked_in_worktree(NFU_LOCK_FILE))
                .map_err(git_diag)?;
            *last_written.borrow_mut() = Some(serialized);
            Ok(())
        };
        let discover_baseline = || {
            let baseline = self
                .prepare_working_tree_worktree(candidate.base_head, candidate.base_locks)
                .map_err(|err| {
                    let kind = err.kind();
                    EvalDiag::from_error(err, kind)
                })?;
            let mut base_policy =
                resolve_effective_policy(self.nix, baseline.path(), candidate.target).map_err(
                    |err| {
                        EvalDiag::from_nix(
                            &err,
                            "network error reading baseline policy",
                            "baseline policy evaluation failed",
                            FailureKind::Failure,
                        )
                    },
                )?;
            // The baseline supplies discovered check attributes. The candidate
            // policy applies any configured check override during recovery.
            for entry in base_policy.packages.policy.values_mut() {
                entry.check_attr = None;
            }
            discover_packages(self.nix, baseline.path(), candidate.target, &base_policy)
                .map_err(|err| baseline_discovery_error(&err))
        };
        run(&EvaluationContext {
            nix: self.nix,
            releases: self.releases,
            history: self.history,
            observer: self.observer,
            worktree: worktree.path(),
            target: candidate.target,
            candidate_flake_lock: candidate.flake_lock,
            worktree_lock,
            write_lock: &write_lock,
            discover_baseline: &discover_baseline,
        })
    }

    fn report_progress(&self, message: impl AsRef<str>) {
        self.observer.emit(RunEvent::Status(message.as_ref()));
    }

    fn verbose(&self, message: impl AsRef<str>) {
        self.observer.verbose(message.as_ref());
    }

    fn clear(&self) {
        self.observer.emit(RunEvent::Clear);
    }

    fn record_failure(
        &self,
        action: &str,
        target: &str,
        kind: FailureKind,
        headline: &str,
        details: &str,
    ) -> TransactionError {
        // Nix quotes the lines around an error, and one can hold a cache URL.
        let redactor = CacheUrl::nixos_org();
        let headline = redactor.redact_in(headline);
        let details = redactor.redact_in(details);
        let content = format!(
            "Timestamp: {}\nAction: {action}\nTarget: {target}\nSummary: {headline}\n\n{details}\n",
            now_utc_iso8601(),
        );
        TransactionError::Failed {
            kind,
            message: headline,
            // Diagnostic persistence is best-effort; never mask the primary error headline.
            log_path: self.diagnostics.write(&content).ok(),
        }
    }

    fn map_nix_failure(
        &self,
        action: &str,
        target: &str,
        prefix: &str,
        err: &NixFailure,
    ) -> TransactionError {
        self.clear();
        if err.kind == NixFailureKind::Interrupted {
            return TransactionError::Interrupted;
        }
        self.record_failure(
            action,
            target,
            err.kind.failure_kind(),
            &format!("{prefix}: {}", err.summary),
            &err.format_diagnostic(),
        )
    }

    fn map_eval_diag(&self, action: &str, target: &str, diag: &EvalDiag) -> TransactionError {
        self.clear();
        if diag.kind == FailureKind::Interrupted {
            return TransactionError::Interrupted;
        }
        self.record_failure(action, target, diag.kind, &diag.headline, &diag.log)
    }
}

fn baseline_discovery_error(err: &NixFailure) -> EvalDiag {
    EvalDiag::from_nix(
        err,
        "network error discovering baseline packages",
        "baseline package discovery failed",
        FailureKind::Failure,
    )
}

fn append_empty_packages_warning(
    target: &str,
    eval: &CandidateEvalResult,
    notes: &mut Vec<String>,
) {
    if eval.policy.fallback.enable && eval.packages.is_empty() {
        match eval.policy.packages.mode {
            PackageMode::Explicit => {
                let include = match eval.policy.source {
                    PolicySource::Module => "programs.nfu.packages.include".to_owned(),
                    PolicySource::Entry => format!("packages.include in nfu.targets.{target}"),
                };
                notes.push(format!(
                    "Warning: packages.mode = \"explicit\" has an empty include list; no packages are managed for fallback. Add package names to {include} (or switch to mode = \"auto\")."
                ));
            }
            PackageMode::Auto => notes.push(
                "Warning: automatic package discovery found 0 Home Manager user applications for this target (requires standalone Home Manager or `home-manager.useGlobalPkgs = true`). On NixOS or nix-darwin without Home Manager, set `packages.mode = \"explicit\"` and list packages in `packages.include`."
                    .to_string(),
            ),
        }
    }
}

/// The inputs whose locked source changed, and the inputs of an unchanged input
/// that did, named `input/child`.
fn compute_input_diffs(old: &FlakeLock, new: &FlakeLock) -> Vec<InputDiff> {
    let mut names = BTreeSet::new();
    names.extend(old.root_input_names());
    names.extend(new.root_input_names());
    let mut diffs = Vec::new();
    for name in names {
        let sources = [old, new].map(|lock| lock.root_input_locked(&name).ok());
        if sources[0] != sources[1] {
            diffs.push(input_diff(name, &sources));
            continue;
        }
        let children = |lock: &FlakeLock| lock.input_pins(&name).ok().flatten().unwrap_or_default();
        let after: BTreeMap<_, _> = children(new).into_iter().collect();
        for (child, pin) in children(old) {
            let Some(new_pin) = after.get(&child) else {
                continue;
            };
            let sources = [&pin, new_pin].map(|pin| LockedSource::from_json(pin).ok());
            if sources[0] != sources[1] {
                diffs.push(input_diff(child, &sources));
            }
        }
    }
    diffs
}

fn input_diff(name: String, sources: &[Option<LockedSource>; 2]) -> InputDiff {
    let [old_rev, new_rev] = match sources {
        // A URL can hold credentials.
        [Some(old), Some(new)] => old
            .labels_against(new)
            .map(|label| CacheUrl::nixos_org().redact_in(&label)),
        sources => sources.each_ref().map(|source| {
            source
                .as_ref()
                .map_or_else(|| "-".to_owned(), |source| source.short_rev().to_owned())
        }),
    };
    InputDiff {
        name,
        old_rev,
        new_rev,
    }
}

pub(super) fn validate_update_inputs(inputs: &[String]) -> Result<()> {
    for input in inputs {
        if input.trim().is_empty() || input.starts_with('-') {
            return Err(TransactionError::failure(format!(
                "invalid input name {input:?}: must be a non-empty flake input name not starting with '-'"
            )));
        }
    }
    Ok(())
}
