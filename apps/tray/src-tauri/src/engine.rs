//! Hosting the core auto-switch engine in-process, as `menubar.py` does.
//!
//! The engine is `cswap_core::autoswitch::AutoSwitchEngine`, the same one
//! `cswap auto` runs; the tray adds nothing to its decisions. It runs
//! [`AutoSwitchEngine::run_loop`] on its own thread and shares
//! `autoswitch_state.json` (cooldown, quarantine, health counters, under the
//! state file's lock) with any other engine on the machine, so a CLI
//! `cswap auto` and the tray never undo each other's decisions.
//!
//! One engine at a time: a live one while auto-switch is on, or a dry-run one
//! while the dashboard's Auto view watches with auto-switch off. Events are
//! queued from the engine thread and drained by the tray's sync loop. Each
//! engine gets a generation number, so the end of a replaced engine's thread
//! (a restart starts the replacement before the old loop has returned) is
//! never mistaken for the hosted engine stopping.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use cswap_core::autoswitch::{AutoSwitchEngine, AutoSwitchEvent, EventKind};

/// What the host needs from an engine; [`AutoSwitchEngine`] in the app, a
/// fake in tests.
pub trait Engine: Send + Sync {
    fn run_loop(&self) -> i32;
    fn stop(&self);
}

impl Engine for AutoSwitchEngine {
    fn run_loop(&self) -> i32 {
        AutoSwitchEngine::run_loop(self)
    }
    fn stop(&self) {
        AutoSwitchEngine::stop(self)
    }
}

pub type EventSink = Box<dyn Fn(&AutoSwitchEvent) + Send + Sync>;
/// Builds an engine (`dry_run`, its event sink); an error is the reason it
/// could not start.
pub type Factory = Box<dyn Fn(bool, EventSink) -> Result<Arc<dyn Engine>, String> + Send + Sync>;

/// Something the engine thread reported.
// Short-lived queue items; boxing the common variant buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    Engine {
        dry_run: bool,
        event: AutoSwitchEvent,
    },
    /// The hosted engine's loop ended without the host stopping it.
    Stopped { error: String },
}

#[allow(clippy::large_enum_variant)]
enum Queued {
    Event {
        generation: u64,
        dry_run: bool,
        event: AutoSwitchEvent,
    },
    Exit {
        generation: u64,
        error: Option<String>,
    },
}

struct Hosted {
    generation: u64,
    dry_run: bool,
    engine: Arc<dyn Engine>,
}

#[derive(Default)]
struct Inner {
    current: Option<Hosted>,
    next_generation: u64,
    /// Why no engine runs although one should: a failed start or a loop that
    /// ended. Cleared by the next start or stop.
    failure: Option<String>,
}

/// The engine slot and its event queue.
pub struct EngineHost {
    factory: Factory,
    inner: Mutex<Inner>,
    queue: Arc<Mutex<VecDeque<Queued>>>,
}

/// The host's state, for the menu and the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// `Some(dry_run)` while an engine is hosted.
    pub running: Option<bool>,
    pub failure: Option<String>,
}

impl EngineHost {
    pub fn new(factory: Factory) -> Self {
        EngineHost {
            factory,
            inner: Mutex::new(Inner::default()),
            queue: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self) -> Status {
        let inner = self.lock();
        Status {
            running: inner.current.as_ref().map(|h| h.dry_run),
            failure: inner.failure.clone(),
        }
    }

    /// Host an engine in the given mode. A running engine in the same mode is
    /// kept; one in the other mode is stopped first. Blocking (the engine's
    /// construction reads settings and the store): call it off the UI thread.
    pub fn start(&self, dry_run: bool) -> Result<(), String> {
        let mut inner = self.lock();
        if let Some(h) = &inner.current {
            if h.dry_run == dry_run {
                return Ok(());
            }
            h.engine.stop();
            inner.current = None;
        }
        inner.next_generation += 1;
        let generation = inner.next_generation;
        let queue = self.queue.clone();
        let sink: EventSink = Box::new(move |event| {
            // Runs on the engine thread; must not panic.
            if let Ok(mut q) = queue.lock() {
                q.push_back(Queued::Event {
                    generation,
                    dry_run,
                    event: event.clone(),
                });
            }
        });
        let engine = match (self.factory)(dry_run, sink) {
            Ok(engine) => engine,
            Err(e) => {
                log::warn!(target: "cswap::tray", "auto-switch engine failed to start: {e}");
                inner.failure = Some(e.clone());
                return Err(e);
            }
        };
        inner.failure = None;
        inner.current = Some(Hosted {
            generation,
            dry_run,
            engine: engine.clone(),
        });
        let queue = self.queue.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("cswap-auto-{generation}"))
            .spawn(move || {
                // Whatever ends the loop, report which engine ended; the drain
                // decides whether it is still the hosted one.
                let error = match catch_unwind(AssertUnwindSafe(|| engine.run_loop())) {
                    Ok(_) => None,
                    Err(panic) => Some(panic_message(panic.as_ref())),
                };
                if let Ok(mut q) = queue.lock() {
                    q.push_back(Queued::Exit { generation, error });
                }
            });
        if let Err(e) = spawned {
            let msg = format!("could not start the engine thread: {e}");
            inner.current = None;
            inner.failure = Some(msg.clone());
            return Err(msg);
        }
        Ok(())
    }

    /// Stop the hosted engine, if any; its thread exits on its own.
    pub fn stop(&self) {
        let mut inner = self.lock();
        if let Some(h) = inner.current.take() {
            h.engine.stop();
        }
        inner.failure = None;
    }

    /// Restart a running engine in its mode, to apply changed settings.
    pub fn restart(&self) -> Result<(), String> {
        let Some(dry_run) = self.status().running else {
            return Ok(());
        };
        self.stop();
        self.start(dry_run)
    }

    /// Take the queued events. Events of a replaced engine are dropped, and an
    /// exit counts only for the engine hosted now, which it then clears.
    pub fn drain(&self) -> Vec<HostEvent> {
        let queued: Vec<Queued> = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.drain(..).collect()
        };
        let mut inner = self.lock();
        let mut out = Vec::new();
        for item in queued {
            let current = inner.current.as_ref().map(|h| h.generation);
            match item {
                Queued::Event {
                    generation,
                    dry_run,
                    event,
                } if Some(generation) == current => out.push(HostEvent::Engine { dry_run, event }),
                Queued::Exit { generation, error } if Some(generation) == current => {
                    let error = error.unwrap_or_else(|| "the engine loop ended on its own".into());
                    inner.current = None;
                    inner.failure = Some(error.clone());
                    out.push(HostEvent::Stopped { error });
                }
                _ => {}
            }
        }
        out
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    let text = panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into());
    format!("engine panicked: {text}")
}

/// A desktop notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
}

fn notice(title: &str, body: impl Into<String>) -> Option<Notice> {
    Some(Notice {
        title: title.into(),
        body: body.into(),
    })
}

/// The notification an engine event raises, if any (`_drain_engine_events`).
///
/// A dry-run engine never notifies: it only watches. Errors go through the
/// throttle (`now` is monotonic seconds).
pub fn notice_for(
    event: &HostEvent,
    throttle: &mut crate::format::ErrorThrottle,
    now: f64,
) -> Option<Notice> {
    let (dry_run, ev) = match event {
        HostEvent::Stopped { error } => {
            return notice(
                "Auto-switch stopped",
                format!("{error}. Open the menu to restart it."),
            );
        }
        HostEvent::Engine { dry_run, event } => (*dry_run, event),
    };
    if dry_run {
        return None;
    }
    match &ev.kind {
        EventKind::Switch { .. } => notice("Auto-switched account", ev.human()),
        EventKind::Quarantined { .. } => notice("Account quarantined", ev.human()),
        EventKind::AllExhausted { .. } => notice("All accounts exhausted", ev.human()),
        // e.g. an autoswitch.model name no account reports: emitted once per
        // run, and dropping it would leave the filter silently inert.
        EventKind::ConfigWarning { .. } => notice("Configuration warning", ev.human()),
        // A failed tick. The engine retries by itself; say it once per
        // distinct message, then stay quiet for a while.
        EventKind::Error { message, .. } if throttle.should_surface(message, now) => {
            log::warn!(target: "cswap::tray", "auto-switch {}", ev.human());
            notice("Auto-switch error", ev.human())
        }
        _ => None,
    }
}

/// The active account as far as fallback notices care.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveMark {
    pub number: String,
    pub email: String,
    pub fallback: bool,
}

impl ActiveMark {
    pub fn of(snap: &cswap_core::models::AccountsSnapshot) -> Option<ActiveMark> {
        snap.accounts
            .iter()
            .find(|a| a.is_active)
            .map(|a| ActiveMark {
                number: a.number.clone(),
                email: a.email.clone(),
                fallback: a.fallback,
            })
    }
}

/// "Entered fallback" / "Left fallback" when the active account moves onto or
/// off a fallback account, by any route (the engine, a manual switch, the
/// CLI). Marking the active account as a fallback is not a move and says
/// nothing; neither does the first snapshot.
pub fn fallback_notice(prev: Option<&ActiveMark>, next: Option<&ActiveMark>) -> Option<Notice> {
    let (prev, next) = (prev?, next?);
    if prev.number == next.number || prev.fallback == next.fallback {
        return None;
    }
    if next.fallback {
        notice(
            "Entered fallback account",
            format!(
                "Now on fallback account {} ({}): no primary account had quota left.",
                next.number, next.email
            ),
        )
    } else {
        notice(
            "Left fallback account",
            format!("Back on account {} ({}).", next.number, next.email),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::ErrorThrottle;
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// Runs until stopped, or ends on its own (or panics) when told to.
    struct Fake {
        sink: EventSink,
        stopped: Mutex<bool>,
        cv: Condvar,
        end_on_its_own: AtomicBool,
        panic: bool,
    }

    impl Engine for Fake {
        fn run_loop(&self) -> i32 {
            (self.sink)(&event(EventKind::NoSwitch {
                reason: "below-threshold".into(),
                detail: String::new(),
            }));
            if self.panic {
                panic!("boom");
            }
            let mut stopped = self.stopped.lock().unwrap();
            while !*stopped && !self.end_on_its_own.load(Ordering::SeqCst) {
                stopped = self
                    .cv
                    .wait_timeout(stopped, Duration::from_millis(5))
                    .unwrap()
                    .0;
            }
            0
        }
        fn stop(&self) {
            *self.stopped.lock().unwrap() = true;
            self.cv.notify_all();
        }
    }

    type Made = Arc<Mutex<Vec<Arc<Fake>>>>;

    fn host(panic: bool) -> (EngineHost, Made) {
        let made: Made = Arc::default();
        let m = made.clone();
        let factory: Factory = Box::new(move |_dry, sink| {
            let fake = Arc::new(Fake {
                sink,
                stopped: Mutex::new(false),
                cv: Condvar::new(),
                end_on_its_own: AtomicBool::new(false),
                panic,
            });
            m.lock().unwrap().push(fake.clone());
            Ok(fake as Arc<dyn Engine>)
        });
        (EngineHost::new(factory), made)
    }

    fn event(kind: EventKind) -> AutoSwitchEvent {
        AutoSwitchEvent {
            ts: "2026-01-01T00:00:00Z".into(),
            kind,
        }
    }

    fn drain_until(host: &EngineHost, pred: impl Fn(&[HostEvent]) -> bool) -> Vec<HostEvent> {
        let mut all = Vec::new();
        for _ in 0..400 {
            all.extend(host.drain());
            if pred(&all) {
                return all;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition never met: {all:?}");
    }

    #[test]
    fn start_hosts_one_engine_and_forwards_its_events() {
        let (host, made) = host(false);
        host.start(true).unwrap();
        host.start(true).unwrap(); // same mode: kept
        assert_eq!(made.lock().unwrap().len(), 1);
        assert_eq!(host.status().running, Some(true));
        let events = drain_until(&host, |e| !e.is_empty());
        assert!(matches!(
            &events[0],
            HostEvent::Engine { dry_run: true, .. }
        ));
        host.stop();
        assert_eq!(
            host.status(),
            Status {
                running: None,
                failure: None
            }
        );
    }

    #[test]
    fn switching_mode_replaces_the_engine_and_drops_the_old_exit() {
        let (host, made) = host(false);
        host.start(true).unwrap();
        host.start(false).unwrap();
        assert_eq!(made.lock().unwrap().len(), 2);
        assert!(*made.lock().unwrap()[0].stopped.lock().unwrap());
        // The old engine's exit and events never count against the new one.
        let events = drain_until(&host, |e| {
            e.iter()
                .any(|x| matches!(x, HostEvent::Engine { dry_run: false, .. }))
        });
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, HostEvent::Stopped { .. }))
        );
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, HostEvent::Engine { dry_run: true, .. }))
        );
        assert_eq!(host.status().running, Some(false));
        host.stop();
    }

    #[test]
    fn a_loop_that_ends_on_its_own_is_reported_and_cleared() {
        let (host, made) = host(false);
        host.start(false).unwrap();
        made.lock().unwrap()[0]
            .end_on_its_own
            .store(true, Ordering::SeqCst);
        let events = drain_until(&host, |e| {
            e.iter().any(|x| matches!(x, HostEvent::Stopped { .. }))
        });
        assert!(events.contains(&HostEvent::Stopped {
            error: "the engine loop ended on its own".into()
        }));
        let status = host.status();
        assert_eq!(status.running, None);
        assert_eq!(
            status.failure.as_deref(),
            Some("the engine loop ended on its own")
        );
        // A restart from the health row clears the failure.
        host.start(false).unwrap();
        assert_eq!(host.status().failure, None);
        host.stop();
    }

    #[test]
    fn a_panicking_loop_is_reported() {
        let (host, _made) = host(true);
        host.start(false).unwrap();
        let events = drain_until(&host, |e| {
            e.iter().any(|x| matches!(x, HostEvent::Stopped { .. }))
        });
        assert!(events.contains(&HostEvent::Stopped {
            error: "engine panicked: boom".into()
        }));
    }

    #[test]
    fn a_failed_start_is_remembered() {
        let host = EngineHost::new(Box::new(|_, _| Err("bad settings".into())));
        assert_eq!(host.start(false), Err("bad settings".into()));
        assert_eq!(
            host.status(),
            Status {
                running: None,
                failure: Some("bad settings".into())
            }
        );
        host.stop();
        assert_eq!(host.status().failure, None);
    }

    #[test]
    fn notices_for_live_events_only() {
        let mut t = ErrorThrottle::default();
        let switch = event(EventKind::Switch {
            trigger: "proactive".into(),
            from: Some(serde_json::json!({"number": "1"})),
            to: Some(serde_json::json!({"number": "2", "email": "b@x.io"})),
            warnings: vec![],
            dry_run: false,
        });
        let live = HostEvent::Engine {
            dry_run: false,
            event: switch.clone(),
        };
        assert_eq!(
            notice_for(&live, &mut t, 0.0),
            Some(Notice {
                title: "Auto-switched account".into(),
                body: "Switched Account-1 -> Account-2 (b@x.io) (proactive)".into()
            })
        );
        let dry = HostEvent::Engine {
            dry_run: true,
            event: switch,
        };
        assert_eq!(notice_for(&dry, &mut t, 0.0), None);
        let titles: Vec<Option<String>> = [
            EventKind::Quarantined {
                number: "1".into(),
                email: "a@x.io".into(),
                reason: "dead".into(),
            },
            EventKind::AllExhausted {
                earliest_reset_at: None,
            },
            EventKind::ConfigWarning {
                message: "no model Fabel".into(),
            },
            EventKind::Sleep {
                seconds: 600.0,
                until: "x".into(),
            },
        ]
        .into_iter()
        .map(|kind| {
            notice_for(
                &HostEvent::Engine {
                    dry_run: false,
                    event: event(kind),
                },
                &mut t,
                0.0,
            )
            .map(|n| n.title)
        })
        .collect();
        assert_eq!(
            titles,
            [
                Some("Account quarantined".into()),
                Some("All accounts exhausted".into()),
                Some("Configuration warning".into()),
                None
            ]
        );
        let stopped = HostEvent::Stopped { error: "x".into() };
        assert_eq!(
            notice_for(&stopped, &mut t, 0.0).unwrap().title,
            "Auto-switch stopped"
        );
    }

    #[test]
    fn engine_errors_are_throttled() {
        let mut t = ErrorThrottle::default();
        let err = |msg: &str| HostEvent::Engine {
            dry_run: false,
            event: event(EventKind::Error {
                message: msg.into(),
                transient: true,
            }),
        };
        assert!(notice_for(&err("timeout 1"), &mut t, 0.0).is_some());
        assert!(notice_for(&err("timeout 2"), &mut t, 5.0).is_none());
    }

    #[test]
    fn fallback_moves_notify_both_ways() {
        let mark = |n: &str, fallback| ActiveMark {
            number: n.into(),
            email: format!("{n}@x.io"),
            fallback,
        };
        let entered = fallback_notice(Some(&mark("1", false)), Some(&mark("3", true))).unwrap();
        assert_eq!(entered.title, "Entered fallback account");
        assert!(entered.body.contains("account 3 (3@x.io)"));
        let left = fallback_notice(Some(&mark("3", true)), Some(&mark("1", false))).unwrap();
        assert_eq!(left.title, "Left fallback account");
        // No move, a flag flip on the same account, a primary-to-primary move,
        // or a first snapshot: nothing.
        assert_eq!(
            fallback_notice(Some(&mark("1", false)), Some(&mark("1", true))),
            None
        );
        assert_eq!(
            fallback_notice(Some(&mark("1", false)), Some(&mark("2", false))),
            None
        );
        assert_eq!(fallback_notice(None, Some(&mark("3", true))), None);
    }
}
