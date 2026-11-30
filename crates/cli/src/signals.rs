//! Ctrl-C and SIGTERM for `cswap auto`.
//!
//! A signal handler may only touch atomics, so the handlers set a flag and a
//! watcher thread turns it into [`AutoRunner::stop`], which wakes the loop
//! from its sleep; the tick in progress finishes first. A second Ctrl-C
//! while the first is pending exits at once with 130, so a tick stuck on the
//! network can still be abandoned. Only the binaries install these
//! ([`crate::Context::handle_signals`]); a process has one set of handlers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::auto::AutoRunner;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static TERMINATED: AtomicBool = AtomicBool::new(false);

/// How often the watcher looks at the flags.
const POLL: Duration = Duration::from_millis(100);

/// The installed handlers, for asking afterwards whether Ctrl-C ended the run.
pub struct Watch;

impl Watch {
    /// Ctrl-C (not SIGTERM) asked the run to stop.
    pub fn interrupted(&self) -> bool {
        INTERRUPTED.load(Ordering::SeqCst)
    }
}

/// Install the handlers and stop `engine` when one fires.
pub fn watch(engine: Arc<dyn AutoRunner>) -> Watch {
    install();
    std::thread::spawn(move || {
        loop {
            if INTERRUPTED.load(Ordering::SeqCst) || TERMINATED.load(Ordering::SeqCst) {
                engine.stop();
                return;
            }
            std::thread::sleep(POLL);
        }
    });
    Watch
}

#[cfg(unix)]
fn install() {
    extern "C" fn on_sigint(_: libc::c_int) {
        if INTERRUPTED.swap(true, Ordering::SeqCst) {
            // SAFETY: _exit is async-signal-safe.
            unsafe { libc::_exit(130) };
        }
    }
    extern "C" fn on_sigterm(_: libc::c_int) {
        TERMINATED.store(true, Ordering::SeqCst);
    }
    // SAFETY: the handlers only touch atomics and call _exit, both
    // async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGINT,
            on_sigint as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            on_sigterm as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
}

#[cfg(windows)]
fn install() {
    use windows_sys::Win32::Foundation::{FALSE, TRUE};
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn on_ctrl(kind: u32) -> windows_sys::core::BOOL {
        if kind != CTRL_C_EVENT && kind != CTRL_BREAK_EVENT {
            return FALSE;
        }
        if INTERRUPTED.swap(true, Ordering::SeqCst) {
            // Not handled: the default handler ends the process.
            return FALSE;
        }
        TRUE
    }
    // SAFETY: registers a handler that only touches an atomic.
    unsafe {
        SetConsoleCtrlHandler(Some(on_ctrl), TRUE);
    }
}

#[cfg(not(any(unix, windows)))]
fn install() {}
