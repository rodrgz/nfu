use crate::history::{BuildIdentity, Validation};
use crate::lockfile::{NFU_LOCK_FILE, NfuLock};
use crate::resolution::{NixFailure, NixFailureKind};

use super::workspace::GitWorkspacePort;
use super::{
    CheckoutLocks, LockPairStatus, Result, StatusOptions, StatusReport, TransactionDeps,
    TransactionError,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn status(&self, opts: &StatusOptions) -> Result<StatusReport> {
        let repo = self.repo;
        self.refuse_nfu_toml()?;
        let locks = CheckoutLocks::read(repo)?;
        locks.parse_flake(&repo.root().join("flake.lock"))?;
        let lock_path = repo.root().join(NFU_LOCK_FILE);
        let nfu_lock = locks.parse_nfu(&lock_path)?;

        // A flake that does not evaluate still has locks and a history to show.
        let (target, installable, configuration_error) = match self.read_config(repo.root()) {
            Ok(config) => {
                let config = config?;
                let target = config.select_target(opts.target.as_deref())?;
                (target.name.clone(), Some(target.build_installable()), None)
            }
            Err(error) if error.kind == NixFailureKind::Interrupted => {
                return Err(TransactionError::Interrupted);
            }
            Err(error) => {
                let target = self.known_target(opts, &nfu_lock, &error)?;
                (target, None, Some(error.summary))
            }
        };

        nfu_lock
            .validate_paths(&target)
            .map_err(|source| TransactionError::LockfileFile {
                path: lock_path.clone(),
                source,
            })?;
        let last_successful_build = self
            .history
            .latest_for_target(&target)?
            .map(|r| r.validated_at);
        let active_overrides = nfu_lock.effective_overrides(&target);
        let lock_pair_status = match (locks.flake.as_deref(), locks.nfu.as_deref(), installable) {
            (Some(flake), Some(_), Some(installable)) => {
                let source = repo.tracked_tree_fingerprint()?;
                let identity = BuildIdentity::new(flake, &active_overrides, source)?;
                match self.history.validation(&target, &installable, &identity)? {
                    Validation::Validated => LockPairStatus::Validated,
                    Validation::SourceChanged => LockPairStatus::SourceChanged,
                    Validation::Unknown => LockPairStatus::Pending,
                }
            }
            (Some(_), Some(_), None) => LockPairStatus::Unknown,
            _ => LockPairStatus::Missing,
        };
        let last_failure_log = self
            .diagnostics
            .existing_path()
            .map(|path| path.to_string_lossy().into_owned());
        let active_count = active_overrides.len();

        Ok(StatusReport {
            lock_present: locks.nfu.is_some(),
            lock_pair_status,
            target,
            last_successful_build,
            active_overrides,
            active_count,
            last_failure_log,
            configuration_error,
        })
    }

    /// The target to report when the configuration can't be read: the one asked
    /// for, or the only one that nfu.lock and the history know.
    fn known_target(
        &self,
        opts: &StatusOptions,
        nfu_lock: &NfuLock,
        error: &NixFailure,
    ) -> Result<String> {
        if let Some(target) = &opts.target {
            return Ok(target.clone());
        }
        let mut known = self.history.targets()?;
        known.extend(nfu_lock.target_names().map(str::to_owned));
        if known.len() == 1
            && let Some(only) = known.pop_first()
        {
            return Ok(only);
        }
        let names = if known.is_empty() {
            String::new()
        } else {
            let known: Vec<String> = known.into_iter().collect();
            format!(" (nfu.lock and the history know {})", known.join(", "))
        };
        Err(TransactionError::Failed {
            kind: error.kind.failure_kind(),
            message: format!(
                "could not read the `nfu` output of flake.nix: {}\nPass --target <name> to see what the locks and the last build say for it{names}.",
                error.summary
            ),
            log_path: None,
        })
    }
}
