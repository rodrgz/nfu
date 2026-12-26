use super::*;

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
        let last_failure_log = self
            .diagnostics
            .existing_path()
            .map(|path| path.to_string_lossy().to_string());
        let active_overrides = nfu_lock.effective_overrides(&target.name);
        let active_count = active_overrides.len();

        Ok(StatusReport {
            lock_present: repo.file_exists(&lock_path),
            target: target.name.clone(),
            validated_commit,
            last_successful_build,
            active_overrides,
            active_count,
            last_failure_log,
        })
    }
}
