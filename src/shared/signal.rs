use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Once};

use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::flag;
use thiserror::Error;

static INTERRUPTED: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));
static SIGNAL_HANDLERS_INSTALLED: Once = Once::new();

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[error("operation interrupted by signal")]
pub struct Interrupted;

/// Installs handlers for `SIGINT` e `SIGTERM`.
pub fn install_signal_handlers() {
    SIGNAL_HANDLERS_INSTALLED.call_once(|| {
        // The first signal allows cleanup. A second exits immediately with
        // the conventional status for that signal.
        let _ = flag::register_conditional_shutdown(SIGINT, 130, Arc::clone(&INTERRUPTED));
        let _ = flag::register_conditional_shutdown(SIGTERM, 143, Arc::clone(&INTERRUPTED));
        let _ = flag::register(SIGINT, Arc::clone(&INTERRUPTED));
        let _ = flag::register(SIGTERM, Arc::clone(&INTERRUPTED));
    });
}

pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub fn check_interrupted() -> Result<(), Interrupted> {
    if is_interrupted() {
        Err(Interrupted)
    } else {
        Ok(())
    }
}

/// Clears the interruption flag between signal tests.
#[cfg(test)]
#[allow(dead_code, reason = "available to tests that inject signals")]
pub fn reset_interrupted_for_tests() {
    INTERRUPTED.store(false, Ordering::SeqCst);
}
