use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Once};

use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::flag;
use thiserror::Error;

static INTERRUPTED: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));
static SIGNAL_HANDLERS_INSTALLED: Once = Once::new();

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[error("operation interrupted by signal")]
pub(crate) struct Interrupted;

/// Installs handlers for `SIGINT` and `SIGTERM`.
pub(crate) fn install_signal_handlers() {
    SIGNAL_HANDLERS_INSTALLED.call_once(|| {
        // The first signal allows cleanup. A second exits immediately with
        // the conventional status for that signal. Registration errors are
        // best-effort: failing to hook a signal should not abort startup.
        let _ = flag::register_conditional_shutdown(SIGINT, 130, Arc::clone(&INTERRUPTED));
        let _ = flag::register_conditional_shutdown(SIGTERM, 143, Arc::clone(&INTERRUPTED));
        let _ = flag::register(SIGINT, Arc::clone(&INTERRUPTED));
        let _ = flag::register(SIGTERM, Arc::clone(&INTERRUPTED));
    });
}

pub(crate) fn is_interrupted() -> bool {
    // Independent sticky flag written by `signal_hook::flag` with Relaxed;
    // no auxiliary shared state is synchronized through it.
    INTERRUPTED.load(Ordering::Relaxed)
}

pub(crate) fn check_interrupted() -> Result<(), Interrupted> {
    if is_interrupted() {
        Err(Interrupted)
    } else {
        Ok(())
    }
}
