/// Progress and diagnostic events emitted during CLI runs.
pub enum RunEvent<'a> {
    Status(&'a str),
    Verbose(&'a str),
    Clear,
}

/// Port implemented by terminal/presentation observers.
pub trait RunObserverPort {
    fn emit(&self, event: RunEvent<'_>);
}
