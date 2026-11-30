//! The active read's verdict, per thread.
//!
//! `_build_accounts_info` records the verdict of the active slot's own read;
//! the usage sentinel, the rotation resync and the consume gate read it later.
//! It is a fact about ONE read, so it is kept per thread: the TUI runs two
//! lanes on one switcher (a store refresh while a normal one is in flight),
//! and a build's unconditional reset erased the other lane's verdict
//! (measured against a 4 ms window: 60 of 60 lost), after which the consume
//! gate POSTs a possibly-spent grant.
//!
//! Python keeps it in a `threading.local`; here it is a map keyed by thread
//! id on the switcher, so it stays per switcher as Python's is.

use std::thread;

use super::Switcher;
use crate::credentials::ActiveCredentials;

/// The verdict of a thread that never read: clean.
fn clean() -> ActiveCredentials {
    ActiveCredentials {
        value: Some(String::new()),
        keychain_unavailable: false,
        degraded: false,
    }
}

impl Switcher {
    /// Record THIS thread's active-read verdict; `None` clears it.
    pub fn record_active_verdict(&self, active: Option<ActiveCredentials>) {
        let mut verdicts = self
            .active_verdicts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let id = thread::current().id();
        match active {
            Some(a) => {
                verdicts.insert(id, a);
            }
            None => {
                verdicts.remove(&id);
            }
        }
    }

    fn own_verdict(&self) -> Option<ActiveCredentials> {
        self.active_verdicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&thread::current().id())
            .cloned()
    }

    /// This thread's active-read verdict; a clean one if it never read.
    pub fn active_verdict(&self) -> ActiveCredentials {
        self.own_verdict().unwrap_or_else(clean)
    }

    /// Wrap `f` so the thread that runs it inherits THIS thread's verdict.
    ///
    /// Per-thread keeps two TUI lanes from erasing each other's verdict, but
    /// `_fetch_active_usage` always runs on a pool worker that never read:
    /// measured 30/30 verdicts lost, and the consume gate never fired.
    ///
    /// After `f` returns, the running thread's previous verdict is put back
    /// unless `f` recorded one of its own, so short-lived workers leave no
    /// entry behind.
    pub fn with_active_verdict<'a, A, R>(
        &'a self,
        f: impl Fn(A) -> R + 'a,
    ) -> impl Fn(A) -> R + 'a {
        let verdict = self.active_verdict();
        move |arg| {
            let previous = self.own_verdict();
            self.record_active_verdict(Some(verdict.clone()));
            let out = f(arg);
            if self.own_verdict().as_ref() == Some(&verdict) {
                self.record_active_verdict(previous);
            }
            out
        }
    }

    /// The macOS OAuth Keychain read failed and nothing covered it.
    pub fn active_keychain_unavailable(&self) -> bool {
        self.active_verdict().keychain_unavailable
    }

    /// Whether THIS thread's active read outright FAILED (a plaintext-file
    /// I/O error), as opposed to a genuinely absent credential.
    ///
    /// `keychain_unavailable` alone misses this off macOS: the file-read-error
    /// arm leaves it false where there is no Keychain to fail, so
    /// `value == None` is the only signal that separates readable, absent and
    /// could-not-be-read. The backup side's `_slot_token_dead` uses the same
    /// test.
    pub fn active_read_unreadable(&self) -> bool {
        self.active_verdict().value.is_none()
    }

    /// The active read was served by a fallback after the Keychain failed:
    /// the bytes may be a superseded generation.
    pub fn active_read_degraded(&self) -> bool {
        self.active_verdict().degraded
    }
}
