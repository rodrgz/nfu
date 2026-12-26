use super::*;

impl<G: GitWorkspacePort> TransactionDeps<'_, G> {
    pub(crate) fn status(&mut self, opts: &StatusOptions) -> Result<StatusReport> {
        let repo = self.repo;
        let config = self.load_config()?;
        let target = config.select_target(opts.target.as_deref())?;
        let lock_path = repo.root().join(&config.lock_file);
        let nfu_lock = self.load_nfu_lock(&lock_path)?;

        let validated_commit = repo.get_validated_commit(&target.name);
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
            target: target.name.clone(),
            validated_commit,
            last_successful_build,
            active_overrides: nfu_lock.effective_overrides(&target.name),
            last_failure_log,
        })
    }
}
