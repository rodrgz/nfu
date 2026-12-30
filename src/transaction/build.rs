use std::collections::BTreeMap;
use std::path::Path;

use crate::history::{
    ApprovedBuildRecord, HistoryCommitError, LockPairIdentity, PackageHistoryEntry, PackageSource,
};
use crate::lockfile::{FlakeLock, LockedSource, OverrideEntry, OverrideSource};
use crate::policy::{ManagedPackage, RepoConfig, TargetConfig};
use crate::resolution::{
    LockedPackages, resolve_effective_policy, validate_locked_packages, verify_primary_input_locked,
};
use crate::shared::failure::io_failure_kind;
use crate::shared::signal::check_interrupted;
use crate::shared::time::now_utc_iso8601;

use super::workspace::{GitWorkspacePort, WorktreeHandle};
use super::{
    BuildOptions, BuildReport, CheckoutLocks, Result, RunAction, RunPhase, TransactionDeps,
    TransactionError,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn build(&mut self, opts: &BuildOptions) -> Result<BuildReport> {
        let _lock = self.repo.acquire_run_lock()?;
        let config = self.load_config().map_err(build_config_error)?;
        let target = config.select_target(opts.target.as_deref())?;
        self.build_locked(&config, target, opts.out_link.as_deref(), opts.verbose)
    }

    /// Validate the pair with the caller's run lock held.
    pub(super) fn build_locked(
        &mut self,
        config: &RepoConfig,
        target: &TargetConfig,
        out_link: Option<&Path>,
        verbose: bool,
    ) -> Result<BuildReport> {
        let repo = self.repo;
        let lock_file = &config.lock_file;
        let snapshot = repo.capture_snapshot(lock_file).map_err(invalid_pair)?;
        let locks =
            CheckoutLocks::read_snapshot(repo, &snapshot, lock_file).map_err(build_config_error)?;
        repo.verify_snapshot(&snapshot, lock_file)?;

        let flake_path = repo.root().join("flake.lock");
        let flake_lock = locks.parse_flake(&flake_path).map_err(invalid_pair)?;
        let (Some(flake_lock), Some(flake_bytes)) = (flake_lock, locks.flake.as_deref()) else {
            return Err(missing_lock(&flake_path));
        };
        let nfu_path = repo.root().join(lock_file);
        let nfu_bytes = locks
            .nfu
            .as_deref()
            .ok_or_else(|| missing_lock(&nfu_path))?;
        let nfu_lock = locks.parse_nfu(&nfu_path).map_err(invalid_pair)?;
        nfu_lock.validate_paths(&target.name).map_err(|source| {
            invalid_pair(TransactionError::LockfileFile {
                path: nfu_path,
                source,
            })
        })?;

        let overrides = nfu_lock.effective_overrides(&target.name);
        let base_head = repo.snapshot_head(&snapshot);
        let worktree = self
            .prepare_working_tree_worktree(base_head, lock_file, &locks, verbose)
            .map_err(build_config_error)?;
        let cwd = worktree.path();
        let name = target.name.as_str();
        let installable = target.build_installable();
        self.report_progress(format!("Checking locked flake inputs for '{name}'"));
        self.nix.check_locked_inputs(cwd).map_err(|error| {
            self.map_nix_failure(
                "build",
                name,
                "failed to use flake.lock (run `nfu update` to prepare the lock pair)",
                &error,
            )
        })?;
        let policy = resolve_effective_policy(self.nix, cwd, config, target).map_err(|error| {
            self.map_nix_failure("build", name, "failed to read target policy", &error)
        })?;
        verify_primary_input_locked(target, &policy, &flake_lock).map_err(invalid_pair)?;

        let roots = tempfile::Builder::new()
            .prefix("nfu-build-")
            .tempdir()
            .map_err(|error| {
                let message = format!("failed to create temporary Nix output roots: {error}");
                self.record_failure("build", name, io_failure_kind(&error), &message, &message)
            })?;
        self.report_progress(format!("Validating locked packages for '{name}'"));
        let packages = validate_locked_packages(
            self.nix,
            LockedPackages {
                cwd,
                temporary_roots: roots.path(),
                target,
                policy: &policy,
                flake_lock: &flake_lock,
                overrides: &overrides,
                verbose,
            },
        )
        .map_err(|error| {
            self.map_nix_failure("build", name, "locked package validation failed", &error)
        })?;
        if target.checks {
            self.report_progress(format!("Running flake checks for '{name}'"));
            self.nix.flake_check(cwd, verbose).map_err(|error| {
                self.map_nix_failure("build", name, "nix flake check failed", &error)
            })?;
        }
        self.report_progress(format!("Building '{name}'"));
        let outputs = self
            .nix
            .build_target(
                cwd,
                &installable,
                &roots.path().join("target"),
                policy.build_command.as_deref(),
                verbose,
            )
            .map_err(|error| self.map_nix_failure("build", name, "target build failed", &error))?;
        self.clear();

        check_interrupted().map_err(|_| TransactionError::Interrupted)?;
        repo.verify_snapshot(&snapshot, lock_file)?;
        let receipt = build_history_record(
            target,
            &policy.inputs.primary,
            &flake_lock,
            &packages,
            &overrides,
            LockPairIdentity::new(flake_bytes, nfu_bytes),
        )
        .map_err(invalid_pair)?;
        let prepared = self.history.prepare_append().map_err(|error| {
            let message = format!("failed to prepare history append: {error}");
            self.record_failure("build", name, error.kind(), &message, &message)
        })?;
        let out_links = if let Some(requested) = out_link {
            repo.verify_snapshot(&snapshot, lock_file)?;
            let path = repo.root().join(requested);
            self.nix
                .publish_output_links(repo.root(), &path, &outputs)
                .map_err(|error| {
                    self.map_nix_failure("build", name, "output link publication failed", &error)
                })?
        } else {
            Vec::new()
        };

        let final_check = check_interrupted()
            .map_err(|_| TransactionError::Interrupted)
            .and_then(|()| {
                repo.verify_snapshot(&snapshot, lock_file)
                    .map_err(Into::into)
            });
        if let Err(error) = final_check {
            return Err(if out_links.is_empty() {
                error
            } else {
                error.reworded(with_published_links(error.message(), &out_links))
            });
        }
        self.history
            .commit_append(prepared, &receipt)
            .map_err(|error| {
                let message = approval_failure_message(&error, &out_links);
                self.record_failure("build", name, error.kind(), &message, &message)
            })?;
        self.diagnostics.clear();

        Ok(BuildReport {
            action: RunAction::Build,
            phase: RunPhase::Validated,
            target: target.name.clone(),
            out_paths: outputs
                .into_iter()
                .map(|output| output.store_path)
                .collect(),
            out_links,
        })
    }
}

fn build_config_error(error: TransactionError) -> TransactionError {
    match error {
        TransactionError::Workspace(ref source) if source.is_interrupted() => {
            TransactionError::Interrupted
        }
        TransactionError::Workspace(_) => invalid_pair(error),
        _ => error,
    }
}

fn invalid_pair(error: impl Into<TransactionError>) -> TransactionError {
    let error = error.into();
    error.reworded(with_update_hint(&error.message()))
}

fn missing_lock(path: &Path) -> TransactionError {
    TransactionError::failure(with_update_hint(&format!("{} is missing", path.display())))
}

fn with_update_hint(message: &str) -> String {
    format!("{message}. Run `nfu update` to prepare the lock pair.")
}

fn with_published_links(message: String, links: &[String]) -> String {
    if links.is_empty() {
        message
    } else {
        format!(
            "{message}\nOutput links were published at {}.",
            links.join(", ")
        )
    }
}

fn approval_failure_message(error: &HistoryCommitError, links: &[String]) -> String {
    let message = match error {
        HistoryCommitError::Serialize(_) => error.to_string(),
        HistoryCommitError::Write {
            rollback_error: None,
            ..
        } => format!("{error}. Run `nfu build` again to record approval."),
        HistoryCommitError::Write { .. } => {
            format!("{error}. Inspect history before running `nfu build` again.")
        }
        HistoryCommitError::Sync(_) => {
            format!(
                "{error}. Approval durability is unconfirmed. Check `nfu status` before running `nfu build` again."
            )
        }
    };
    with_published_links(message, links)
}

pub(super) fn build_history_record(
    target: &TargetConfig,
    primary_input: &str,
    flake_lock: &FlakeLock,
    packages: &[ManagedPackage],
    overrides: &BTreeMap<String, OverrideEntry>,
    identity: LockPairIdentity,
) -> Result<ApprovedBuildRecord> {
    // Targets without managed packages can build without a nixpkgs input.
    let primary_locked = if packages.is_empty() {
        flake_lock.root_input_locked(primary_input).ok()
    } else {
        Some(flake_lock.root_input_locked(primary_input)?)
    };
    let mut entries = BTreeMap::new();
    for package in packages {
        let (source, input, locked) = match overrides.get(&package.attr).map(|entry| &entry.source)
        {
            None => (PackageSource::Primary, primary_input, None),
            Some(OverrideSource::Input { input }) => (
                PackageSource::Input,
                input.as_str(),
                Some(flake_lock.root_input_locked(input)?),
            ),
            Some(OverrideSource::Release { locked }) => {
                (PackageSource::Release, primary_input, Some(locked.clone()))
            }
            Some(OverrideSource::LastKnownGood { locked, .. }) => (
                PackageSource::LastKnownGood,
                primary_input,
                Some(locked.clone()),
            ),
        };
        let pin = if source == PackageSource::Primary {
            primary_locked.as_ref()
        } else {
            locked.as_ref()
        };
        entries.insert(
            package.attr.clone(),
            PackageHistoryEntry {
                rev: pin.and_then(LockedSource::rev).map(str::to_owned),
                locked,
                source,
                version: package.version.clone(),
                input: Some(input.to_owned()),
            },
        );
    }
    Ok(ApprovedBuildRecord {
        schema_version: 1,
        validated_at: now_utc_iso8601(),
        target: target.name.clone(),
        installable: Some(target.build_installable()),
        lock_pair: Some(identity),
        commit: None,
        primary_input: primary_input.to_owned(),
        primary_locked,
        packages: entries,
    })
}
