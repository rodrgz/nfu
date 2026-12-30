use crate::history::{BuildIdentity, Validation};

use super::workspace::GitWorkspacePort;
use super::{
    CheckoutLocks, LockPairStatus, Result, StatusOptions, StatusReport, TransactionDeps,
    TransactionError,
};

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn status(&self, opts: &StatusOptions) -> Result<StatusReport> {
        let repo = self.repo;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;
        let locks = CheckoutLocks::read(repo, &config.lock_file)?;
        locks.parse_flake(&repo.root().join("flake.lock"))?;
        let lock_path = repo.root().join(&config.lock_file);
        let nfu_lock = locks.parse_nfu(&lock_path)?;

        nfu_lock
            .validate_paths(&target.name)
            .map_err(|source| TransactionError::LockfileFile {
                path: lock_path.clone(),
                source,
            })?;
        let last_successful_build = self
            .history
            .latest_for_target(&target.name)?
            .map(|r| r.validated_at);
        let active_overrides = nfu_lock.effective_overrides(&target.name);
        let lock_pair_status = match (locks.flake.as_deref(), locks.nfu.as_deref()) {
            (Some(flake), Some(_)) => {
                let source = repo.tracked_tree_fingerprint(&config.lock_file)?;
                let identity = BuildIdentity::new(flake, &active_overrides, source)?;
                match self.history.validation(
                    &target.name,
                    &target.build_installable(),
                    &identity,
                )? {
                    Validation::Validated => LockPairStatus::Validated,
                    Validation::SourceChanged => LockPairStatus::SourceChanged,
                    Validation::Unknown => LockPairStatus::Pending,
                }
            }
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
            target: target.name.clone(),
            last_successful_build,
            active_overrides,
            active_count,
            last_failure_log,
        })
    }
}
