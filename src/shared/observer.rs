/// Progress and diagnostic events emitted during CLI runs.
pub(crate) enum RunEvent<'a> {
    Status(&'a str),
    Verbose(&'a str),
    Clear,
}

/// Port implemented by terminal/presentation observers.
pub(crate) trait RunObserverPort {
    /// Whether `Verbose` events are shown is the observer's decision.
    fn emit(&self, event: RunEvent<'_>);

    fn verbose(&self, message: &str) {
        self.emit(RunEvent::Verbose(message));
    }
}
