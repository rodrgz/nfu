use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Once, PoisonError};
use std::thread;

use libc::c_int;
use rustix::process::{Pid, Signal, kill_process_group};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use signal_hook::{flag, low_level};
use thiserror::Error;

/// The signal that asked the run to stop, or zero. A second signal overwrites
/// it, but then the process exits at once.
static STOP_SIGNAL: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);
/// Process group of the command being supervised. Locked while it is killed, so
/// that its leader can't be reaped and its PID can't be reused before that. Only
/// threads lock it, never a signal handler.
static ACTIVE_GROUP: Mutex<Option<Pid>> = Mutex::new(None);
static SIGNAL_HANDLERS_INSTALLED: Once = Once::new();

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[error("operation interrupted by signal")]
pub(crate) struct Interrupted;

/// Installs handlers for `SIGINT`, `SIGTERM` and `SIGHUP`.
pub(crate) fn install_signal_handlers() {
    SIGNAL_HANDLERS_INSTALLED.call_once(|| {
        let mut signals = vec![SIGINT, SIGTERM];
        // `nohup` ignores SIGHUP so that the run outlives its terminal.
        if !is_ignored(SIGHUP) {
            signals.push(SIGHUP);
        }
        install(&signals);
    });
}

/// The first signal allows cleanup. A second one kills the running command and
/// exits immediately with the conventional status for that signal.
fn install(signals: &[c_int]) {
    // Registration errors are best-effort: failing to hook a signal should not
    // abort startup.
    let Ok(mut received) = Signals::new(signals) else {
        return;
    };
    // The flag is set inside the handler, so a command that the same signal
    // ended is never seen to fail before the signal is.
    for &signal in signals {
        if let Ok(value) = usize::try_from(signal) {
            let _ = flag::register_usize(signal, Arc::clone(&STOP_SIGNAL), value);
        }
    }
    thread::spawn(move || {
        if let Some(signal) = received.forever().nth(1) {
            // The leader is our child and is not reaped while the group is
            // recorded, nor while this holds the lock.
            let active = active_group();
            if let Some(group) = *active {
                let _ = kill_process_group(group, Signal::KILL);
            }
            low_level::exit(exit_status(signal));
        }
    });
}

/// The conventional exit status of a process that a signal stopped.
pub(crate) const fn exit_status(signal: c_int) -> c_int {
    128 + signal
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
pub(crate) fn set_active_group(leader: Pid) {
    *active_group() = Some(leader);
}

/// Forgets the group. Call before reaping its leader, which frees the PID.
pub(crate) fn clear_active_group() {
    *active_group() = None;
}

fn active_group() -> MutexGuard<'static, Option<Pid>> {
    ACTIVE_GROUP.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn is_interrupted() -> bool {
    stop_signal().is_some()
}

pub(crate) fn stop_signal() -> Option<c_int> {
    // Independent sticky value; no auxiliary shared state is synchronized
    // through it.
    let signal = c_int::try_from(STOP_SIGNAL.load(Ordering::Relaxed)).ok()?;
    (signal != 0).then_some(signal)
}

pub(crate) fn check_interrupted() -> Result<(), Interrupted> {
    if is_interrupted() {
        Err(Interrupted)
    } else {
        Ok(())
    }
}
