mod init;
mod plan;
mod promote;
mod retry;
mod rollback;
#[cfg(test)]
mod tests;
mod update;
pub(crate) mod workspace;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use crate::history::{ApprovedBuildRecord, HistoryError, HistoryLedgerPort};
use crate::lockfile::{FlakeLock, LockfileError, NfuLock, OverrideEntry, OverrideTransition};
use crate::policy::{PackageMode, PolicyError, RepoConfig, TargetConfig, TargetType};
use crate::resolution::{
    CandidateEvalResult, EvalDiag, EvalFailureKind, EvaluationContext, NixFailure, NixFailureKind,
    NixToolchainPort, ReleaseArchivePort, RunEvent, RunObserverPort, discover_packages,
    evaluate_candidate_in_worktree, resolve_effective_policy,
};
use crate::shared::diagnostics::DiagnosticLog;
use crate::shared::signal::check_interrupted;
use crate::shared::time::now_utc_iso8601;

use self::workspace::{GitWorkspacePort, WorktreeHandle};

type Result<T> = std::result::Result<T, TransactionError>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum TransactionError {
    #[error(transparent)]
    Workspace(#[from] workspace::GitError),
    #[error(transparent)]
    Policy(#[from] PolicyError),
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
    #[error(transparent)]
    History(#[from] HistoryError),
    #[error("operation interrupted by signal; temporary state cleaned up")]
    Interrupted,
    #[error("{0}")]
    Failure(String),
    #[error("{write_error}\nFailed to restore flake.lock: {restore_error}")]
    RestoreFlakeLock {
        #[source]
        write_error: workspace::GitError,
        restore_error: workspace::GitError,
    },
}

pub(crate) struct TransactionDeps<'a, G> {
    pub repo: &'a G,
    pub nix: &'a dyn NixToolchainPort,
    pub releases: &'a dyn ReleaseArchivePort,
    pub history: &'a mut dyn HistoryLedgerPort,
    pub observer: &'a dyn RunObserverPort,
    pub diagnostics: &'a DiagnosticLog,
}

pub(crate) const UPDATE_INPUTS_COMMIT_MSG: &str = "chore(flake): update inputs";
pub(crate) const UPDATE_OVERRIDES_COMMIT_MSG: &str = "chore(flake): update nfu overrides";
pub(crate) const REVERT_ALL_COMMIT_MSG: &str = "revert(flake): restore all input updates";

#[derive(Debug, Clone)]
pub(crate) struct InitOptions {
    pub(crate) target: Option<String>,
    pub(crate) mode: Option<PackageMode>,
    pub(crate) validate_baseline: bool,
    pub(crate) force: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PlanOptions {
    pub(crate) target: Option<String>,
    pub(crate) inputs: Vec<String>,
    pub(crate) verbose: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct UpdateOptions {
    pub(crate) target: Option<String>,
    pub(crate) inputs: Vec<String>,
    pub(crate) no_commit: bool,
    pub(crate) verbose: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RetryOptions {
    pub(crate) target: Option<String>,
    pub(crate) no_commit: bool,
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
    ToValidated,
}

#[derive(Debug, Clone)]
pub(crate) struct RollbackOptions {
    pub(crate) mode: RollbackMode,
    pub(crate) target: Option<String>,
    pub(crate) no_commit: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InputDiff {
    pub(crate) name: String,
    pub(crate) old_rev: String,
    pub(crate) new_rev: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunReport {
    pub(crate) action: String,
    pub(crate) target: String,
    pub(crate) input_diffs: Vec<InputDiff>,
    pub(crate) transitions: Vec<OverrideTransition>,
    pub(crate) active_overrides: BTreeMap<String, OverrideEntry>,
    pub(crate) flake_lock_changed: bool,
    pub(crate) nfu_lock_changed: bool,
    pub(crate) promoted: bool,
    pub(crate) committed_sha: Option<String>,
    pub(crate) validated_ref_updated: bool,
    pub(crate) notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct StatusReport {
    pub(crate) lock_present: bool,
    pub(crate) target: String,
    pub(crate) validated_commit: Option<String>,
    pub(crate) last_successful_build: Option<String>,
    pub(crate) active_overrides: BTreeMap<String, OverrideEntry>,
    pub(crate) last_failure_log: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitReport {
    pub(crate) discovery_warning: Option<String>,
    pub(crate) created_toml: bool,
    pub(crate) created_lock: bool,
    #[serde(rename = "target")]
    pub(crate) detected_target: String,
    #[serde(rename = "type")]
    pub(crate) detected_type: TargetType,
    #[serde(rename = "attr")]
    pub(crate) detected_attr: String,
    pub(crate) primary_input: String,
    pub(crate) secondary_input: Option<String>,
    pub(crate) baseline_validated_sha: Option<String>,
    #[serde(skip)]
    pub(crate) snippet: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RollbackReport {
    pub(crate) mode: String,
    pub(crate) message: String,
    pub(crate) committed_sha: Option<String>,
    pub(crate) recovery_commands: Vec<String>,
}

struct Candidate<'a> {
    config: &'a RepoConfig,
    target: &'a TargetConfig,
    flake_lock: &'a FlakeLock,
    base_head: &'a str,
    ephemeral_baseline: Option<&'a ApprovedBuildRecord>,
    dry_run_only: bool,
    verbose: bool,
}

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn status(&self, opts: &StatusOptions) -> Result<StatusReport> {
        let repo = self.repo;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;
        let lock_path = repo.root().join(&config.lock_file);
        let nfu_lock = self.load_nfu_lock(&lock_path)?;

        nfu_lock
            .validate_paths(&target.name)
            .map_err(|e| TransactionError::Failure(format!("{}: {e}", lock_path.display())))?;
        let validated_commit = self.validated_commit(&target.name)?;
        let last_successful_build = self
            .history
            .latest_for_target(&target.name)?
            .map(|r| r.validated_at);
        let failure_path = self.diagnostics.path();
        let last_failure_log = if failure_path.exists() {
            Some(failure_path.to_string_lossy().to_string())
        } else {
            None
        };

        Ok(StatusReport {
            lock_present: repo.file_exists(&lock_path),
            target: target.name.clone(),
            validated_commit,
            last_successful_build,
            active_overrides: nfu_lock.effective_overrides(&target.name),
            last_failure_log,
        })
    }

    // Legacy refs can belong to multiple targets. Trust them only if the
    // latest approval for this exact target records the same commit.
    fn validated_commit(&self, target: &str) -> Result<Option<String>> {
        let reference = workspace::validated_ref_name(target);
        if let Some(commit) = self.repo.read_ref(&reference) {
            return Ok(Some(commit));
        }
        let legacy = workspace::legacy_ref_name(target);
        if legacy != reference
            && let Some(commit) = self.repo.read_ref(&legacy)
            && self
                .history
                .latest_for_target(target)?
                .is_some_and(|record| record.commit == commit)
        {
            return Ok(Some(commit));
        }
        Ok(None)
    }

    fn load_config(&self) -> Result<RepoConfig> {
        let path = self.repo.root().join("nfu.toml");
        crate::shared::fs_atomic::check_path(self.repo.root(), Path::new("nfu.toml"))
            .map_err(|err| workspace::GitError::Filesystem(err.to_string()))?;
        let raw = self.repo.read_file(&path)?.ok_or_else(|| {
            TransactionError::Failure(format!(
                "nfu.toml missing in '{}'. Run nfu init there or change to the intended Git flake. The current Git flake takes precedence over $FLAKE.",
                self.repo.root().display()
            ))
        })?;
        let config = RepoConfig::parse_toml(&raw)
            .map_err(|e| TransactionError::Failure(format!("{}: {e}", path.display())))?;
        workspace::check_lock_paths(self.repo.root(), &config.lock_file)?;
        Ok(config)
    }

    fn read_required(&self, path: &Path) -> Result<String> {
        self.repo.read_file(path)?.ok_or_else(|| {
            TransactionError::Failure(format!(
                "failed to read '{}': {}",
                path.display(),
                std::io::Error::from(std::io::ErrorKind::NotFound)
            ))
        })
    }

    fn load_flake_lock(&self, path: &Path) -> Result<FlakeLock> {
        self.read_required(path)?
            .parse::<FlakeLock>()
            .map_err(|e| TransactionError::Failure(format!("{}: {e}", path.display())))
    }

    fn load_nfu_lock(&self, path: &Path) -> Result<NfuLock> {
        match self.repo.read_file(path)? {
            Some(raw) => raw
                .parse::<NfuLock>()
                .map_err(|e| TransactionError::Failure(format!("{}: {e}", path.display()))),
            None => Ok(NfuLock::empty()),
        }
    }

    fn ensure_flake_lock_present(&self) -> Result<()> {
        if !self.repo.file_exists(&self.repo.root().join("flake.lock")) {
            return Err(TransactionError::Failure(format!(
                "flake.lock not found in '{}'",
                self.repo.root().display()
            )));
        }
        Ok(())
    }

    fn evaluate_candidate(
        &self,
        worktree: &G::Worktree,
        candidate: Candidate<'_>,
    ) -> std::result::Result<CandidateEvalResult, EvalDiag> {
        workspace::check_lock_paths(worktree.path(), &candidate.config.lock_file)
            .map_err(|err| EvalDiag::from_error(err, EvalFailureKind::Other))?;
        let worktree_lock_path = worktree.path().join(&candidate.config.lock_file);
        let worktree_lock = self
            .load_nfu_lock(&worktree_lock_path)
            .map_err(|err| EvalDiag::from_error(err, EvalFailureKind::Other))?;
        let write_lock = |lock: &NfuLock| {
            lock.validate_paths(&candidate.target.name)
                .map_err(|err| EvalDiag::from_error(err, EvalFailureKind::Other))?;
            workspace::check_lock_paths(worktree.path(), &candidate.config.lock_file)
                .and_then(|()| {
                    self.repo
                        .write_file(&worktree_lock_path, &lock.to_pretty_string())
                })
                .and_then(|()| worktree.ensure_tracked_in_worktree(&candidate.config.lock_file))
                .map_err(|err| {
                    let kind = if err.is_interrupted() {
                        EvalFailureKind::Interrupted
                    } else {
                        EvalFailureKind::Other
                    };
                    EvalDiag::from_error(err, kind)
                })
        };
        let discover_baseline = |policy: &crate::policy::EffectivePolicy| {
            let baseline = self
                .repo
                .create_worktree(candidate.base_head)
                .map_err(|err| {
                    let kind = if err.is_interrupted() {
                        EvalFailureKind::Interrupted
                    } else {
                        EvalFailureKind::Other
                    };
                    EvalDiag::from_error(err, kind)
                })?;
            workspace::check_lock_paths(baseline.path(), &candidate.config.lock_file)
                .map_err(|err| EvalDiag::from_error(err, EvalFailureKind::Other))?;
            let base_policy = match resolve_effective_policy(
                self.nix,
                baseline.path(),
                candidate.config,
                candidate.target,
            ) {
                Ok(base_policy) => base_policy,
                Err(err) if err.aborts_resolution() => {
                    return Err(baseline_discovery_error(err));
                }
                Err(_) => policy.clone(),
            };
            discover_packages(self.nix, baseline.path(), candidate.target, &base_policy)
                .map_err(baseline_discovery_error)
        };
        if candidate.ephemeral_baseline.is_none()
            && self
                .validated_commit(&candidate.target.name)
                .map_err(|err| EvalDiag::from_error(err, EvalFailureKind::Other))?
                .is_some()
            && self
                .history
                .latest_for_target(&candidate.target.name)
                .map_err(|err| EvalDiag::from_error(err, EvalFailureKind::Other))?
                .is_none()
        {
            self.report_progress(format!(
                "[{}] Validated Git ref {} exists, but .git/nfu/history.jsonl has no package history for this target. Continuing with configured fallbacks.",
                candidate.target.name,
                workspace::validated_ref_name(&candidate.target.name)
            ));
        }
        let history = promote::BaselineOverlayHistory {
            base: self.history,
            ephemeral: candidate.ephemeral_baseline,
        };
        evaluate_candidate_in_worktree(EvaluationContext {
            nix: self.nix,
            releases: self.releases,
            history: &history,
            observer: self.observer,
            worktree: worktree.path(),
            config: candidate.config,
            target: candidate.target,
            candidate_flake_lock: candidate.flake_lock,
            worktree_lock,
            write_lock: &write_lock,
            discover_baseline: &discover_baseline,
            dry_run_only: candidate.dry_run_only,
            verbose: candidate.verbose,
        })
    }

    fn report_progress(&self, message: impl AsRef<str>) {
        self.observer.emit(RunEvent::Status(message.as_ref()));
    }

    fn verbose(&self, message: impl AsRef<str>) {
        self.observer.emit(RunEvent::Verbose(message.as_ref()));
    }

    fn clear(&self) {
        self.observer.emit(RunEvent::Clear);
    }

    fn record_failure_msg(
        &self,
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
            details,
        );
        match self.diagnostics.write(&content) {
            Ok(path) => format!(
                "{}\nDiagnostic log preserved at: {}",
                headline,
                path.display()
            ),
            Err(_) => headline.to_string(),
        }
    }

    fn record_failure(
        &self,
        action: &str,
        target: &str,
        headline: &str,
        details: &str,
    ) -> TransactionError {
        TransactionError::Failure(self.record_failure_msg(action, target, headline, details))
    }

    fn map_nix_failure(
        &self,
        action: &str,
        target: &str,
        prefix: &str,
        err: NixFailure,
    ) -> TransactionError {
        self.clear();
        if err.kind == NixFailureKind::Interrupted {
            return TransactionError::Interrupted;
        }
        self.record_failure(
            action,
            target,
            &format!("{prefix}: {}", err.summary),
            &err.format_diagnostic(),
        )
    }

    fn map_eval_diag(&self, action: &str, target: &str, diag: EvalDiag) -> TransactionError {
        self.clear();
        if diag.kind == EvalFailureKind::Interrupted {
            return TransactionError::Interrupted;
        }
        self.record_failure(action, target, &diag.headline, &diag.log)
    }
}

fn baseline_discovery_error(err: NixFailure) -> EvalDiag {
    EvalDiag::from_nix(
        err,
        "network error discovering baseline packages",
        "baseline package discovery failed",
        EvalFailureKind::LocalModule,
    )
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

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}

pub(super) fn validate_update_inputs(inputs: &[String]) -> Result<()> {
    for input in inputs {
        if input.trim().is_empty() || input.starts_with('-') {
            return Err(TransactionError::Failure(format!(
                "invalid input name {input:?}: must be a non-empty flake input name not starting with '-'"
            )));
        }
    }
    Ok(())
}

pub(super) fn shell_quote(arg: &str) -> String {
    let is_safe = !arg.is_empty()
        && !arg.starts_with('#')
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'.' | b'_' | b'/' | b'-' | b'@' | b':' | b'+' | b'=' | b'#'
                )
        });
    if is_safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}
