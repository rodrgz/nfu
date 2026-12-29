use std::mem::MaybeUninit;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use libc::c_int;
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::low_level;
use thiserror::Error;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// Process group of the command being supervised, or zero.
static ACTIVE_GROUP: AtomicI32 = AtomicI32::new(0);
static SIGNAL_HANDLERS_INSTALLED: Once = Once::new();

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[error("operation interrupted by signal")]
pub(crate) struct Interrupted;

/// Installs handlers for `SIGINT`, `SIGTERM` and `SIGHUP`.
pub(crate) fn install_signal_handlers() {
    SIGNAL_HANDLERS_INSTALLED.call_once(|| {
        install(SIGINT, 130);
        install(SIGTERM, 143);
        // `nohup` ignores SIGHUP so that the run outlives its terminal.
        if !is_ignored(SIGHUP) {
            install(SIGHUP, 129);
        }
    });
}

fn install(signal: c_int, status: c_int) {
    // Registration errors are best-effort: failing to hook a signal should not
    // abort startup.
    // SAFETY: the handler only uses atomics, kill and _exit, which are all
    // async-signal-safe.
    let _ = unsafe { low_level::register(signal, move || on_signal(status)) };
}

/// The first signal allows cleanup. A second one kills the running command and
/// exits immediately with the conventional status for that signal.
fn on_signal(status: c_int) {
    if !INTERRUPTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let group = ACTIVE_GROUP.load(Ordering::SeqCst);
    if group > 1 {
        // SAFETY: a negative PID below -1 selects only that process group, whose
        // leader is our child and is not reaped while the group is recorded.
        unsafe {
            let _ = libc::kill(-group, libc::SIGKILL);
        }
    }
    low_level::exit(status);
}

fn is_ignored(signal: c_int) -> bool {
    let mut action = MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: a null new action only queries, and action points to writable
    // storage for one sigaction.
    let result = unsafe { libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) };
    // SAFETY: the buffer was zero initialized and sigaction filled it.
    result == 0 && unsafe { action.assume_init() }.sa_sigaction == libc::SIG_IGN
}

/// Records the process group to kill on a second signal.
pub(crate) fn set_active_group(leader: u32) {
    if let Ok(group) = c_int::try_from(leader) {
        ACTIVE_GROUP.store(group, Ordering::SeqCst);
    }
}

/// Forgets the group. Call before reaping its leader, which frees the PID.
pub(crate) fn clear_active_group() {
    ACTIVE_GROUP.store(0, Ordering::SeqCst);
}

pub(crate) fn is_interrupted() -> bool {
    // Independent sticky flag; no auxiliary shared state is synchronized
    // through it.
    INTERRUPTED.load(Ordering::Relaxed)
}

pub(crate) fn check_interrupted() -> Result<(), Interrupted> {
    if is_interrupted() {
        Err(Interrupted)
    } else {
        Ok(())
    }
}
