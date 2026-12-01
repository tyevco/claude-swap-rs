//! The tray's state over one [`Switcher`]: the snapshot it shows, its
//! settings, the hosted engine, the Auto view's event log, and every account
//! operation the menu and the dashboard run.
//!
//! **Who hosts auto-switch.** While the background service (`cswap service`,
//! [`cswap_core::service`]) is installed, it hosts the engine and the app
//! never runs one of its own: the on/off choice starts and stops the service,
//! the Auto view shows the service's decisions (read back from its JSON-lines
//! log) instead of running a dry-run engine, and its switches, quarantines and
//! exhaustion notify as the app's own engine's would. When the service is
//! found running while the app's engine runs, the app's engine is stopped.
//! Without the service, the engine runs in this app as before. No Tauri types: `tray.rs` and
//! `commands.rs` call in here from worker threads.
//!
//! Every method may block (file locks, Keychain subprocesses, the network).
//! Never call one on the UI thread.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime};

use cswap_core::autoswitch::{AutoSwitchEngine, AutoSwitchEvent, EventKind};
use cswap_core::models::AccountsSnapshot;
use cswap_core::printer::Printer;
use cswap_core::service::{self, Runner, Service, ServiceStatus};
use cswap_core::settings::{self as core_settings, AutoSwitchSettings};
use cswap_core::snapshot_source::SnapshotSource;
use cswap_core::switcher::console::Captured;
use cswap_core::switcher::{Console, Switcher};
use cswap_core::{Env, Error};
use serde::Serialize;
use serde_json::Value;

use crate::engine::{self, ActiveMark, EngineHost, Factory, HostEvent, Notice};
use crate::format::{self, ErrorThrottle};
use crate::launch;
use crate::menu_model::Action;
use crate::settings::{self, TraySettings};
use crate::view::{self, EngineView, ServiceView, SnapshotView};

/// `format::usage_log_key`: an account's last-logged (5h, 7d) figures.
type UsageKey = (Option<f64>, Option<f64>);

/// Entries the Auto view's decision log keeps.
pub const LOG_LIMIT: usize = 500;

/// One line of the Auto view's decision log.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub ts: String,
    pub kind: String,
    pub text: String,
    pub dry_run: bool,
    /// `accent` (a switch), `warn`, `crit`, `muted` or `normal`: the colour.
    pub role: &'static str,
}

impl LogEntry {
    pub fn of(event: &HostEvent) -> LogEntry {
        match event {
            HostEvent::Stopped { error } => LogEntry {
                ts: String::new(),
                kind: "engine-stopped".into(),
                text: format!("engine stopped: {error}"),
                dry_run: false,
                role: "warn",
            },
            HostEvent::Engine { dry_run, event } => LogEntry {
                ts: event.ts.clone(),
                kind: event.kind_name().into(),
                text: event.human(),
                dry_run: *dry_run,
                role: role_of(event),
            },
        }
    }

    pub fn note(text: impl Into<String>) -> LogEntry {
        LogEntry {
            ts: String::new(),
            kind: "note".into(),
            text: text.into(),
            dry_run: false,
            role: "muted",
        }
    }
}

/// `autoview._EVENT_ROLES` and `_QUIET_KINDS`.
fn role_of(event: &AutoSwitchEvent) -> &'static str {
    match event.kind {
        EventKind::Switch { .. } => "accent",
        EventKind::Error { .. } | EventKind::Quarantined { .. } => "warn",
        EventKind::AllExhausted { .. } => "crit",
        EventKind::Poll { .. }
        | EventKind::NoSwitch { .. }
        | EventKind::Sleep { .. }
        | EventKind::Unquarantined { .. } => "muted",
        EventKind::ConfigWarning { .. } => "normal",
    }
}

/// What a drain of the engine produced, for the tray to act on.
#[derive(Debug, Default)]
pub struct Drained {
    pub entries: Vec<LogEntry>,
    pub notices: Vec<Notice>,
    /// A live switch happened: refresh the display now.
    pub switched: bool,
    /// The hosted engine stopped on its own: re-render the menu.
    pub stopped: bool,
}

/// The tray's core.
pub struct Core {
    pub env: Env,
    pub switcher: Arc<Switcher>,
    source: SnapshotSource<Arc<Switcher>>,
    out: Captured,
    err: Captured,
    settings: Mutex<TraySettings>,
    settings_path: PathBuf,
    snapshot: Mutex<Option<AccountsSnapshot>>,
    pub engine: EngineHost,
    log: Mutex<VecDeque<LogEntry>>,
    /// Serializes account operations, so one operation's output is not read
    /// back as another's.
    ops: Mutex<()>,
    /// One snapshot pass at a time (the source's pacing state is touched by
    /// one worker).
    refreshing: AtomicBool,
    throttle: Mutex<ErrorThrottle>,
    last_usage_log: Mutex<BTreeMap<String, UsageKey>>,
    last_active: Mutex<Option<ActiveMark>>,
    config_mtime: Mutex<Option<SystemTime>>,
    started: Instant,
    service_runner: Arc<dyn Runner>,
    /// The background service as last checked.
    service: Mutex<Option<ServiceStatus>>,
    /// How far the service log has been read; `None` before the first read.
    service_log: Mutex<Option<u64>>,
    /// The `cswap` the service runs, when set (tests); otherwise found beside
    /// the app or on `PATH`.
    cli_override: Mutex<Option<PathBuf>>,
}

/// What a service check found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ServiceCheck {
    /// Installed, running or the pid changed.
    pub changed: bool,
    /// The service was found running and the app's own engine was stopped.
    pub took_over: bool,
}

/// Bytes of an existing service log read back at the first look.
const SERVICE_LOG_BACKFILL: u64 = 64 * 1024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// An error as the user should read it.
pub fn error_text(e: &Error) -> String {
    match e {
        // The Keychain did not answer (locked, or `security` timed out). A
        // login item reads the Keychain like any other process of the user's
        // session, so relaunching from a terminal is not a fix.
        Error::CredentialRead(_) | Error::KeychainTimeout(_) | Error::KeychainBackedOff(_) => {
            format!(
                "Couldn't read the active credential: the Keychain didn't answer (locked, or the \
                 security call timed out). Unlock it or try again in a moment; `cswap add` in a \
                 terminal shows the full error. ({e})"
            )
        }
        _ => e.to_string(),
    }
}

impl Core {
    /// Open the real account store for this user: the process environment,
    /// the rotating log, and the tray's settings (migrated once from the
    /// Python menu bar's). Blocking.
    pub fn open() -> Result<Arc<Core>, String> {
        let env = Env::from_process();
        let (console, out, err) = Console::captured(Printer::default());
        let switcher = Switcher::new(env.clone(), console, false).map_err(|e| error_text(&e))?;
        cswap::logging::install(&env, &switcher.backup_dir, false);
        let runner: Arc<dyn Runner> = Arc::new(service::SystemRunner::new(&env));
        Ok(Core::with_switcher(
            env,
            Arc::new(switcher),
            out,
            err,
            None,
            runner,
        ))
    }

    /// The `demo` feature's core: a sandboxed temporary store seeded with
    /// [`cswap_core::demo`]'s fictional accounts, its canned readings renewed
    /// before their hold lapses. Never reads or writes the real home or
    /// Keychain, and runs no service manager (the sandbox refuses it).
    #[cfg(feature = "demo")]
    pub fn open_demo() -> Result<Arc<Core>, String> {
        static ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let root = ROOT.get_or_init(|| tempfile::tempdir().expect("demo: temporary root"));
        let env = cswap_core::demo::env(root.path());
        let (quiet, _, _) = Console::captured(Printer::default());
        let seeder = Switcher::new(env.clone(), quiet, false).map_err(|e| error_text(&e))?;
        cswap_core::demo::seed(&seeder).map_err(|e| error_text(&e))?;
        let (console, out, err) = Console::captured(Printer::default());
        let switcher =
            Arc::new(Switcher::new(env.clone(), console, false).map_err(|e| error_text(&e))?);
        cswap::logging::install(&env, &switcher.backup_dir, false);
        let renew = switcher.clone();
        let _ = std::thread::Builder::new()
            .name("cswap-demo".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(cswap_core::demo::REFRESH_EVERY);
                    if let Err(e) = cswap_core::demo::refresh_readings(&renew) {
                        log::warn!(target: "cswap::tray", "demo readings: {e}");
                    }
                }
            });
        let runner: Arc<dyn Runner> = Arc::new(service::SystemRunner::new(&env));
        Ok(Core::with_switcher(env, switcher, out, err, None, runner))
    }

    /// A core over `switcher`. `factory` builds engines; `None` builds the
    /// real [`AutoSwitchEngine`] from the current `autoswitch.*` settings.
    pub fn with_switcher(
        env: Env,
        switcher: Arc<Switcher>,
        out: Captured,
        err: Captured,
        factory: Option<Factory>,
        service_runner: Arc<dyn Runner>,
    ) -> Arc<Core> {
        let factory = factory.unwrap_or_else(|| {
            let sw = switcher.clone();
            Box::new(move |dry_run, sink| {
                let settings = core_settings::load_settings(&sw.backup_dir);
                let engine = AutoSwitchEngine::new(sw.clone(), settings, sink, dry_run, None);
                Ok(Arc::new(engine) as Arc<dyn engine::Engine>)
            })
        });
        let (settings, origin) = settings::load_or_migrate(&env, &switcher.backup_dir);
        if origin == settings::Origin::Migrated {
            log::info!(target: "cswap::tray", "tray settings migrated from the menu bar's");
        }
        Arc::new(Core {
            settings_path: settings::settings_path(&switcher.backup_dir),
            source: SnapshotSource::new(switcher.clone()),
            env,
            switcher,
            out,
            err,
            settings: Mutex::new(settings),
            snapshot: Mutex::new(None),
            engine: EngineHost::new(factory),
            log: Mutex::new(VecDeque::new()),
            ops: Mutex::new(()),
            refreshing: AtomicBool::new(false),
            throttle: Mutex::new(ErrorThrottle::default()),
            last_usage_log: Mutex::new(BTreeMap::new()),
            last_active: Mutex::new(None),
            config_mtime: Mutex::new(None),
            started: Instant::now(),
            service_runner,
            service: Mutex::new(None),
            service_log: Mutex::new(None),
            cli_override: Mutex::new(None),
        })
    }

    pub fn now(&self) -> f64 {
        self.env
            .clock
            .now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }

    // -- settings -------------------------------------------------------------

    pub fn settings(&self) -> TraySettings {
        lock(&self.settings).clone()
    }

    /// Change the tray settings and persist them.
    pub fn update_settings(
        &self,
        f: impl FnOnce(&mut TraySettings),
    ) -> Result<TraySettings, String> {
        let mut s = lock(&self.settings);
        let mut next = s.clone();
        f(&mut next);
        next.save(&self.env, &self.settings_path)
            .map_err(|e| error_text(&e))?;
        *s = next.clone();
        Ok(next)
    }

    pub fn autoswitch_settings(&self) -> AutoSwitchSettings {
        core_settings::load_settings(&self.switcher.backup_dir)
    }

    /// `cswap config set <key> <value>`; restarts a running engine so the
    /// change applies at once.
    pub fn set_core_setting(&self, key: &str, value: &str) -> Result<(), String> {
        core_settings::set_setting(&self.env, &self.switcher.backup_dir, key, value)
            .map_err(|e| error_text(&e))?;
        if key.starts_with("autoswitch.") {
            self.autoswitch_settings_changed()?;
        }
        Ok(())
    }

    /// Restart whatever hosts the engine, which reads its settings at start:
    /// this app's engine, or a running background service.
    pub fn autoswitch_settings_changed(&self) -> Result<(), String> {
        self.engine.restart()?;
        if self.service_status().is_some_and(|s| s.running) {
            self.service()?.restart().map_err(|e| error_text(&e))?;
        }
        Ok(())
    }

    // -- engine ---------------------------------------------------------------

    /// Turn auto-switch on or off (live engine), persisting the choice. A
    /// dry-run engine the Auto view runs is replaced either way.
    pub fn set_auto_switch(&self, enabled: bool, keep_watching: bool) -> Result<(), String> {
        self.update_settings(|s| s.auto_switch_enabled = enabled)?;
        if self.service_hosts() {
            let r = if enabled {
                self.service_action(&Action::ServiceStart)
            } else {
                self.service_action(&Action::ServiceStop)
            };
            return r.map(drop);
        }
        if enabled {
            self.push_log(LogEntry::note(
                "— engine started: LIVE (will switch accounts) —",
            ));
            self.engine.start(false)
        } else if keep_watching {
            self.push_log(LogEntry::note(
                "— engine started: DRY-RUN (watching only) —",
            ));
            self.engine.start(true)
        } else {
            self.engine.stop();
            Ok(())
        }
    }

    /// Start the live engine when auto-switch is on (launch, health-row restart).
    pub fn ensure_engine(&self) -> Result<(), String> {
        if self.service_hosts() {
            return Ok(());
        }
        if self.settings().auto_switch_enabled {
            self.engine.start(false)
        } else {
            Ok(())
        }
    }

    /// The Auto view opened or closed. With auto-switch off, opening runs a
    /// dry-run engine (opening a view never starts switching on its own) and
    /// closing stops it; a live engine is left alone.
    pub fn watch_auto(&self, open: bool) -> Result<(), String> {
        if self.settings().auto_switch_enabled || self.service_hosts() {
            return Ok(());
        }
        if open {
            if self.engine.status().running != Some(true) {
                self.push_log(LogEntry::note(
                    "— engine started: DRY-RUN (watching only) —",
                ));
            }
            self.engine.start(true)
        } else {
            self.engine.stop();
            Ok(())
        }
    }

    pub fn engine_view(&self) -> EngineView {
        let status = self.engine.status();
        let settings = self.settings();
        let live = status.running == Some(false);
        let (health, attention) = self.health();
        let svc = self.service_status();
        let service = svc.as_ref().map(ServiceView::of);
        if let Some(svc) = svc.filter(|s| s.installed) {
            return EngineView {
                enabled: svc.running,
                running: svc.running,
                dry_run: false,
                failure: None,
                health,
                attention,
                host: "service",
                service,
            };
        }
        EngineView {
            enabled: settings.auto_switch_enabled,
            running: status.running.is_some(),
            dry_run: status.running == Some(true),
            failure: status.failure,
            health,
            attention: attention && !live,
            host: "app",
            service,
        }
    }

    /// The menu's first row.
    pub fn health(&self) -> (String, bool) {
        let s = self.settings();
        let age = format::active_usage_age(lock(&self.snapshot).as_ref(), self.now());
        if let Some(svc) = self.service_status().filter(|s| s.installed) {
            return format::health_label(true, svc.running, true, age, s.refresh_interval);
        }
        let live = self.engine.status().running == Some(false);
        format::health_label(s.auto_switch_enabled, live, false, age, s.refresh_interval)
    }

    // -- background service ---------------------------------------------------

    /// The service as last checked ([`Core::check_service`]).
    pub fn service_status(&self) -> Option<ServiceStatus> {
        lock(&self.service).clone()
    }

    /// Whether the background service hosts auto-switch (it is installed).
    pub fn service_hosts(&self) -> bool {
        lock(&self.service).as_ref().is_some_and(|s| s.installed)
    }

    fn service(&self) -> Result<Service<'_>, String> {
        Service::new(&self.env, self.service_runner.as_ref()).map_err(|e| error_text(&e))
    }

    /// The `cswap` the service should run: beside this app, else on `PATH`.
    pub fn cli_program(&self) -> Option<PathBuf> {
        if let Some(p) = lock(&self.cli_override).clone() {
            return Some(p);
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(PathBuf::from));
        let program = PathBuf::from(launch::resolve_program(
            exe_dir.as_deref(),
            self.env.var("PATH"),
            &self.env.home,
            self.env.platform,
        ));
        (program.is_absolute() && program.is_file())
            .then(|| service::resolve_program(&self.env, &program))
    }

    #[cfg(test)]
    pub fn set_cli_program(&self, program: PathBuf) {
        *lock(&self.cli_override) = Some(program);
    }

    /// Re-read the service's state. When it runs while this app's engine
    /// runs, the app's engine is stopped (one engine per machine).
    pub fn check_service(&self) -> ServiceCheck {
        let Ok(svc) = self.service() else {
            return ServiceCheck::default();
        };
        let status = svc.status(self.cli_program().as_deref());
        let key = |s: &ServiceStatus| (s.installed, s.running, s.pid);
        let changed = {
            let mut last = lock(&self.service);
            let changed = last.as_ref().map(key) != Some(key(&status));
            *last = Some(status.clone());
            changed
        };
        let mut took_over = false;
        if status.installed && status.running && self.engine.status().running.is_some() {
            self.engine.stop();
            self.push_log(LogEntry::note(
                "— the background service is running auto-switch; this app's engine stopped —",
            ));
            took_over = true;
        }
        ServiceCheck { changed, took_over }
    }

    /// Install, uninstall, start, stop or restart the background service.
    /// The success message, for a toast or notification.
    pub fn service_action(&self, action: &Action) -> Result<String, String> {
        let svc = self.service()?;
        let err = |e: cswap_core::Error| error_text(&e);
        let msg = match action {
            Action::ServiceInstall => {
                let program = self.cli_program().ok_or_else(|| {
                    "Couldn't find the cswap command-line tool beside the app or on PATH. \
                     Install it, or run `cswap service install` in a terminal."
                        .to_string()
                })?;
                svc.install(&program).map_err(err)?;
                self.engine.stop();
                self.update_settings(|s| s.auto_switch_enabled = true)?;
                self.push_log(LogEntry::note(
                    "— auto-switch moved to the background service —",
                ));
                format!(
                    "Auto-switch now runs as a background service ({}), at every login.",
                    program.display()
                )
            }
            Action::ServiceUninstall => {
                svc.uninstall().map_err(err)?;
                *lock(&self.service_log) = None;
                self.check_service();
                self.ensure_engine()?;
                if self.settings().auto_switch_enabled {
                    "Background service removed; auto-switch runs in this app again.".into()
                } else {
                    "Background service removed.".into()
                }
            }
            Action::ServiceStart => {
                svc.start().map_err(err)?;
                "Background service started.".into()
            }
            Action::ServiceStop => {
                svc.stop().map_err(err)?;
                "Background service stopped until the next login.".into()
            }
            Action::ServiceRestart => {
                svc.restart().map_err(err)?;
                "Background service restarted.".into()
            }
            other => return Err(format!("not a service action: {other:?}")),
        };
        self.check_service();
        Ok(msg)
    }

    /// New events in the service's log: logged for the Auto view, and
    /// notified like the app's own live engine's. The first read backfills
    /// the log's tail without notifying.
    pub fn drain_service_log(&self) -> Drained {
        let mut out = Drained::default();
        let Some(status) = self.service_status().filter(|s| s.installed) else {
            return out;
        };
        let mut offset = lock(&self.service_log);
        let first = offset.is_none();
        let Some((events, next)) = read_service_events(&status.log, *offset) else {
            return out;
        };
        *offset = Some(next);
        drop(offset);
        let now = self.started.elapsed().as_secs_f64();
        for event in events {
            let ev = HostEvent::Engine {
                dry_run: false,
                event,
            };
            let entry = LogEntry::of(&ev);
            self.push_log(entry.clone());
            if first {
                continue;
            }
            out.entries.push(entry);
            if matches!(
                &ev,
                HostEvent::Engine {
                    event: AutoSwitchEvent {
                        kind: EventKind::Switch { .. },
                        ..
                    },
                    ..
                }
            ) {
                out.switched = true;
            }
            if let Some(n) = engine::notice_for(&ev, &mut lock(&self.throttle), now) {
                out.notices.push(n);
            }
        }
        out
    }

    /// One dry-run engine tick: what auto-switch would do now. Its events go
    /// to the Auto view's log and are returned.
    pub fn check_once(&self) -> Vec<LogEntry> {
        let events: Arc<Mutex<Vec<AutoSwitchEvent>>> = Arc::default();
        let sink_events = events.clone();
        let engine = AutoSwitchEngine::new(
            self.switcher.clone(),
            self.autoswitch_settings(),
            Box::new(move |e: &AutoSwitchEvent| {
                if let Ok(mut v) = sink_events.lock() {
                    v.push(e.clone());
                }
            }),
            true,
            None,
        );
        let note = LogEntry::note("— one dry-run check —");
        self.push_log(note.clone());
        let mut entries = vec![note];
        let _ = engine.tick();
        for event in lock(&events).drain(..) {
            let entry = LogEntry::of(&HostEvent::Engine {
                dry_run: true,
                event,
            });
            self.push_log(entry.clone());
            entries.push(entry);
        }
        entries
    }

    fn push_log(&self, entry: LogEntry) {
        let mut log = lock(&self.log);
        log.push_back(entry);
        while log.len() > LOG_LIMIT {
            log.pop_front();
        }
    }

    pub fn log_entries(&self) -> Vec<LogEntry> {
        lock(&self.log).iter().cloned().collect()
    }

    /// Take the engine's events: log them, decide their notifications.
    pub fn drain_engine(&self) -> Drained {
        let mut out = Drained::default();
        let now = self.started.elapsed().as_secs_f64();
        for ev in self.engine.drain() {
            let entry = LogEntry::of(&ev);
            self.push_log(entry.clone());
            out.entries.push(entry);
            match &ev {
                HostEvent::Stopped { error } => {
                    log::warn!(
                        target: "cswap::tray",
                        "auto-switch stopped ({error}); the tray keeps showing usage but will \
                         not switch until it is restarted"
                    );
                    out.stopped = true;
                }
                HostEvent::Engine {
                    dry_run: false,
                    event:
                        AutoSwitchEvent {
                            kind: EventKind::Switch { .. },
                            ..
                        },
                } => out.switched = true,
                _ => {}
            }
            if let Some(n) = engine::notice_for(&ev, &mut lock(&self.throttle), now) {
                out.notices.push(n);
            }
        }
        out
    }

    // -- snapshot -------------------------------------------------------------

    pub fn cached_snapshot(&self) -> Option<AccountsSnapshot> {
        lock(&self.snapshot).clone()
    }

    /// One display pass; `None` when another pass is running. Routine passes
    /// read store-only while an engine runs (it paces all fetching); an
    /// explicit refresh (`full`) still runs a store-governed pass. A failure
    /// keeps the last good snapshot. The second value is a fallback notice
    /// when the active account moved onto or off a fallback account.
    pub fn refresh(
        &self,
        full: bool,
    ) -> Option<Result<(AccountsSnapshot, Option<Notice>), String>> {
        if self.refreshing.swap(true, Ordering::SeqCst) {
            return None;
        }
        let result = self.refresh_inner(full);
        self.refreshing.store(false, Ordering::SeqCst);
        Some(result)
    }

    fn refresh_inner(&self, full: bool) -> Result<(AccountsSnapshot, Option<Notice>), String> {
        let hosted = self.engine.status().running.is_some()
            || self.service_status().is_some_and(|s| s.running);
        let store_only = hosted && !full;
        let snap = self
            .source
            .take(full, store_only)
            .map_err(|e| error_text(&e))?;
        self.log_usage(&snap);
        *lock(&self.snapshot) = Some(snap.clone());
        let next = ActiveMark::of(&snap);
        let notice = {
            let mut last = lock(&self.last_active);
            let n = engine::fallback_notice(last.as_ref(), next.as_ref());
            *last = next;
            n
        };
        if store_only {
            self.source.refresh_plans();
        }
        Ok((snap, notice))
    }

    /// Log each account's 5h/7d limits when they change (de-duped per account
    /// on the percentages, so an idle machine does not churn the log).
    fn log_usage(&self, snap: &AccountsSnapshot) {
        let mut last = lock(&self.last_usage_log);
        for acc in &snap.accounts {
            let usage = acc.usage.last_good.as_ref();
            let key = format::usage_log_key(usage);
            if key == (None, None) || last.get(&acc.number) == Some(&key) {
                continue;
            }
            if let Some(line) = format::format_usage_log(&acc.email, usage) {
                log::info!(target: "cswap::tray", "{line}");
                last.insert(acc.number.clone(), key);
            }
        }
    }

    pub fn view(&self, snap: &AccountsSnapshot) -> SnapshotView {
        let auto = self.autoswitch_settings();
        let now = self.now();
        SnapshotView {
            taken_at: snap.taken_at,
            active_number: snap.active_number.clone(),
            accounts: snap
                .accounts
                .iter()
                .map(|a| view::account_view(a, &auto, now))
                .collect(),
            candidates: view::candidates(snap, &auto),
            threshold: auto.threshold,
            weekly_threshold: auto.weekly_threshold,
            strategy: auto.strategy.clone(),
            engine: self.engine_view(),
            fallback: self
                .switcher
                .fallback_report(snap.active_number.as_deref())
                .ok()
                .flatten()
                .map(|r| view::fallback_view(&r, snap, now)),
        }
    }

    /// Whether the active login may have changed since the last look: switches
    /// from any source (the CLI, Claude Code) show within a tick. Gated on the
    /// config file's mtime, and only true when the active email differs from
    /// the snapshot's, since Claude Code rewrites the file often for unrelated
    /// reasons.
    pub fn active_changed(&self) -> bool {
        if self.refreshing.load(Ordering::SeqCst) {
            return false;
        }
        let path = self.switcher.claude_config_path();
        let Ok(mtime) = std::fs::metadata(&path).and_then(|m| m.modified()) else {
            return false;
        };
        {
            let mut last = lock(&self.config_mtime);
            if *last == Some(mtime) {
                return false;
            }
            *last = Some(mtime);
        }
        let current = self.switcher.get_current_account().map(|(email, _)| email);
        let shown = lock(&self.snapshot).as_ref().and_then(|s| {
            s.accounts
                .iter()
                .find(|a| a.is_active)
                .map(|a| a.email.clone())
        });
        current.is_some() && current != shown
    }

    // -- operations -----------------------------------------------------------

    /// Run one account operation; its printed output is the success message.
    pub fn op(
        &self,
        f: impl FnOnce(&Switcher) -> cswap_core::Result<()>,
    ) -> Result<String, String> {
        let _guard = lock(&self.ops);
        self.out.take();
        self.err.take();
        let result = f(&self.switcher);
        let printed = self.out.take();
        let errors = self.err.take();
        match result {
            Ok(()) => Ok(strip_ansi(printed.trim())),
            Err(e) => {
                let mut msg = error_text(&e);
                let extra = strip_ansi(errors.trim());
                if !extra.is_empty() && !msg.contains(&extra) {
                    msg = format!("{msg}\n{extra}");
                }
                Err(msg)
            }
        }
    }

    pub fn switch_to(&self, number: &str) -> Result<String, String> {
        self.op(|s| s.switch_to(number, false, false).map(|_| ()))
    }

    /// `rotate`, `best` or `next-available`.
    pub fn switch(&self, strategy: &str) -> Result<String, String> {
        let strategy = match strategy {
            "rotate" => None,
            "best" | "next-available" => Some(strategy),
            other => return Err(format!("unknown strategy: {other}")),
        };
        self.op(|s| s.switch(strategy, false, &[] as &[&str], None).map(|_| ()))
    }

    /// One per-account policy field: `disabled`, `fallback` (booleans),
    /// `threshold`, `priority` (a number, or null to clear), `alias` (a string,
    /// empty or null to clear).
    pub fn set_policy(&self, number: &str, field: &str, value: &Value) -> Result<String, String> {
        let as_bool = || {
            value
                .as_bool()
                .ok_or_else(|| format!("{field} takes true or false"))
        };
        match field {
            "disabled" => {
                let on = as_bool()?;
                self.op(|s| s.set_account_disabled(number, on))
            }
            "fallback" => {
                let on = as_bool()?;
                self.op(|s| s.set_account_fallback(number, on))
            }
            "threshold" => {
                let v = (!value.is_null()).then_some(value);
                self.op(|s| s.set_account_threshold(number, v))
            }
            "priority" => {
                let v = (!value.is_null()).then_some(value);
                self.op(|s| s.set_account_priority(number, v))
            }
            "alias" => match value.as_str().map(str::trim).filter(|a| !a.is_empty()) {
                Some(alias) => self.op(|s| s.set_alias(number, alias).map(|_| ())),
                None => self.op(|s| s.unset_alias(number).map(|_| ())),
            },
            other => Err(format!("unknown policy field: {other}")),
        }
    }

    /// Store the current Claude Code login (`cswap add`): adds a new account,
    /// or refreshes the stored credentials of the one already managed.
    pub fn add_from_current(&self) -> Result<String, String> {
        if self.switcher.get_current_account().is_none() {
            return Err("No active Claude Code login detected. Log in first.".into());
        }
        self.op(|s| s.add_account(None, true, None))
    }

    pub fn add_token(&self, email: &str, token: &str) -> Result<String, String> {
        let (email, token) = (email.trim(), token.trim());
        if token.is_empty() {
            return Err("Paste a setup token (sk-ant-oat01-…).".into());
        }
        let email = (!email.is_empty()).then_some(email);
        self.op(|s| s.add_account_from_token(token, email, None, true))
    }

    pub fn remove(&self, number: &str) -> Result<String, String> {
        self.op(|s| s.remove_account(number, true))
    }

    pub fn log_path(&self) -> PathBuf {
        self.switcher.backup_dir.join(cswap::logging::LOG_FILENAME)
    }

    pub fn history(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.log_path()).unwrap_or_default();
        format::parse_switch_history(&text, format::SWITCH_HISTORY_LIMIT)
    }

    /// Open a terminal running `cswap login`.
    pub fn open_login_terminal(&self) -> Result<(), String> {
        if cfg!(feature = "demo") {
            return Err("Signing in is off in the demo build.".into());
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(PathBuf::from));
        let program = launch::resolve_program(
            exe_dir.as_deref(),
            self.env.var("PATH"),
            &self.env.home,
            self.env.platform,
        );
        let script = self.switcher.backup_dir.join(launch::LOGIN_COMMAND_NAME);
        if self.env.platform == cswap_core::Platform::MacOs {
            cswap_core::fsutil::atomic_write_text(
                &self.env,
                &script,
                &launch::login_script(&program),
                Default::default(),
            )
            .map_err(|e| error_text(&e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
            }
        }
        let mut last_err = String::from("no terminal found");
        for (cmd, args) in launch::terminal_commands(self.env.platform, &program, &script) {
            match std::process::Command::new(&cmd).args(&args).spawn() {
                Ok(_) => return Ok(()),
                Err(e) => last_err = format!("{cmd}: {e}"),
            }
        }
        Err(format!(
            "Couldn't open a terminal for the sign-in ({last_err}). Run `cswap login` in a \
             terminal instead."
        ))
    }

    /// Reveal the log file (or its directory, before the first line).
    pub fn open_log(&self) -> Result<(), String> {
        let path = self.log_path();
        let is_file = path.is_file();
        let target = if is_file {
            path
        } else {
            self.switcher.backup_dir.clone()
        };
        let (cmd, args) = launch::reveal_command(self.env.platform, &target, is_file);
        std::process::Command::new(&cmd)
            .args(&args)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("{cmd}: {e}"))
    }
}

/// Events in the service log from `offset` (`None`: the first look, which
/// backfills the last [`SERVICE_LOG_BACKFILL`] bytes), and the offset after
/// the last complete line. A log shorter than `offset` was rotated or
/// truncated and is read from its start. Lines that are not event payloads
/// (an error envelope, a panic message) are skipped.
pub fn read_service_events(
    path: &std::path::Path,
    offset: Option<u64>,
) -> Option<(Vec<AutoSwitchEvent>, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = match offset {
        Some(o) if o <= len => o,
        Some(_) => 0,
        None => len.saturating_sub(SERVICE_LOG_BACKFILL),
    };
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.take(len - start).read_to_end(&mut buf).ok()?;
    let complete = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut text = String::from_utf8_lossy(&buf[..complete]).into_owned();
    if offset.is_none() && start > 0 {
        // The backfill starts mid-line.
        text = text
            .split_once('\n')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default();
    }
    let events = text
        .lines()
        .filter(|l| l.starts_with('{'))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| AutoSwitchEvent::from_json(&v))
        .collect();
    Some((events, start + complete as u64))
}

/// Drop ANSI colour sequences (the captured console's printer is colourless,
/// but a styled line from elsewhere must not reach a notification raw).
fn strip_ansi(text: &str) -> String {
    text.split('\u{1b}')
        .enumerate()
        .map(|(i, part)| {
            if i == 0 {
                part
            } else {
                part.find('m').map_or(part, |at| &part[at + 1..])
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{account, reading, snapshot};
    use cswap_core::Platform;

    fn core() -> (tempfile::TempDir, Arc<Core>) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let (console, out, err) = Console::captured(Printer::default());
        let backup = env.home.join(".claude-swap-backup");
        let switcher = Switcher::at(env.clone(), console, false, backup);
        let factory: Factory = Box::new(|_, _| Err("no engines in this test".into()));
        let core = Core::with_switcher(
            env.clone(),
            Arc::new(switcher),
            out,
            err,
            Some(factory),
            Arc::new(service::SystemRunner::new(&env)),
        );
        (tmp, core)
    }

    /// systemctl that succeeds; the unit is active while `active` is set.
    #[derive(Default)]
    struct FakeSystemctl {
        active: std::sync::atomic::AtomicBool,
    }

    impl Runner for FakeSystemctl {
        fn run(&self, _program: &str, args: &[&str]) -> Result<service::CmdOutput, String> {
            let stdout = if args.contains(&"show") && self.active.load(Ordering::SeqCst) {
                "ActiveState=active\nMainPID=4321\n".to_string()
            } else if args.contains(&"show") {
                "ActiveState=inactive\nMainPID=0\n".to_string()
            } else {
                if args.contains(&"restart") || args.contains(&"start") {
                    self.active.store(true, Ordering::SeqCst);
                }
                if args.contains(&"stop") || args.contains(&"--now") {
                    self.active.store(false, Ordering::SeqCst);
                }
                String::new()
            };
            Ok(service::CmdOutput {
                code: 0,
                stdout,
                stderr: String::new(),
            })
        }
    }

    /// A core whose engine factory hosts a fake that runs until stopped,
    /// over a fake systemctl.
    fn service_core() -> (tempfile::TempDir, Arc<Core>, Arc<FakeSystemctl>) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let (console, out, err) = Console::captured(Printer::default());
        let backup = cswap_core::paths::backup_root(&env);
        let switcher = Switcher::at(env.clone(), console, false, backup);
        struct Idle(Mutex<bool>, std::sync::Condvar);
        impl engine::Engine for Idle {
            fn run_loop(&self) -> i32 {
                let mut stopped = self.0.lock().unwrap();
                while !*stopped {
                    stopped = self.1.wait(stopped).unwrap();
                }
                0
            }
            fn stop(&self) {
                *self.0.lock().unwrap() = true;
                self.1.notify_all();
            }
        }
        let factory: Factory = Box::new(|_, _| {
            Ok(Arc::new(Idle(Mutex::new(false), std::sync::Condvar::new()))
                as Arc<dyn engine::Engine>)
        });
        let fake = Arc::new(FakeSystemctl::default());
        let core = Core::with_switcher(
            env.clone(),
            Arc::new(switcher),
            out,
            err,
            Some(factory),
            fake.clone(),
        );
        let bin = env.home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cswap"), b"bin").unwrap();
        core.set_cli_program(bin.join("cswap"));
        (tmp, core, fake)
    }

    #[test]
    fn installing_the_service_stops_the_app_engine_and_hands_over_the_switch() {
        let (_tmp, core, fake) = service_core();
        core.set_auto_switch(true, false).unwrap();
        assert_eq!(core.engine.status().running, Some(false));
        assert_eq!(core.engine_view().host, "app");

        let msg = core.service_action(&Action::ServiceInstall).unwrap();
        assert!(msg.contains("background service"), "{msg}");
        assert_eq!(core.engine.status().running, None, "no second engine");
        let ev = core.engine_view();
        assert_eq!(ev.host, "service");
        assert!(ev.running);
        assert_eq!(ev.service.as_ref().and_then(|s| s.pid), Some(4321));
        assert!(
            core.health()
                .0
                .starts_with("Auto-switch running as a background service")
        );
        // The app never starts its own engine while the service hosts.
        core.ensure_engine().unwrap();
        core.watch_auto(true).unwrap();
        assert_eq!(core.engine.status().running, None);

        // The on/off choice drives the service.
        core.set_auto_switch(false, false).unwrap();
        assert!(!fake.active.load(Ordering::SeqCst));
        let (label, attention) = core.health();
        assert!(attention && label.contains("service stopped"), "{label}");

        // Uninstalling hands auto-switch back to the app.
        core.set_auto_switch(true, false).unwrap();
        core.service_action(&Action::ServiceUninstall).unwrap();
        assert_eq!(core.engine_view().host, "app");
        assert_eq!(core.engine.status().running, Some(false));
        core.engine.stop();
    }

    #[test]
    fn a_running_service_takes_over_from_the_app_engine() {
        let (_tmp, core, fake) = service_core();
        core.set_auto_switch(true, false).unwrap();
        // Installed elsewhere (`cswap service install`).
        let unit = core
            .env
            .home
            .join(".config/systemd/user/cswap-auto.service");
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "ExecStart=\"/x/cswap\" auto --json\n").unwrap();
        fake.active.store(true, Ordering::SeqCst);
        let check = core.check_service();
        assert!(check.changed && check.took_over);
        assert_eq!(core.engine.status().running, None);
        assert!(
            core.log_entries()
                .iter()
                .any(|e| e.text.contains("engine stopped"))
        );
        assert!(!core.check_service().changed);
    }

    #[test]
    fn service_log_events_are_logged_and_notified() {
        let (_tmp, core, fake) = service_core();
        core.service_action(&Action::ServiceInstall).unwrap();
        let log = core.service_status().unwrap().log;
        let line = |kind: &str, extra: &str| {
            format!(
                "{{\"schemaVersion\":1,\"event\":\"{kind}\",\"ts\":\"2026-01-01T00:00:00Z\"{extra}}}\n"
            )
        };
        let old = line(
            "switch",
            r#","trigger":"proactive","from":null,"to":{"number":"1","email":"a@x.io"},"warnings":[],"dryRun":false"#,
        );
        std::fs::write(&log, format!("noise\n{old}")).unwrap();
        // The first read backfills without notifying.
        let d = core.drain_service_log();
        assert!(d.notices.is_empty() && d.entries.is_empty());
        assert!(core.log_entries().iter().any(|e| e.kind == "switch"));

        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        write!(f, "{}", line("switch", r#","trigger":"at-limit","from":{"number":"1"},"to":{"number":"2","email":"b@x.io"},"warnings":[],"dryRun":false"#)).unwrap();
        write!(f, "{{\"partial").unwrap();
        let d = core.drain_service_log();
        assert!(d.switched);
        assert_eq!(d.notices.len(), 1);
        assert_eq!(d.notices[0].title, "Auto-switched account");
        assert_eq!(d.entries.len(), 1);
        assert!(
            core.drain_service_log().entries.is_empty(),
            "partial line waits"
        );

        // A rotated (shorter) log is read from the start.
        std::fs::write(&log, line("all-exhausted", r#","earliestResetAt":null"#)).unwrap();
        let d = core.drain_service_log();
        assert_eq!(d.notices[0].title, "All accounts exhausted");
        let _ = fake;
    }

    #[test]
    fn op_returns_printed_output_or_the_error() {
        let (_tmp, core) = core();
        let ok = core.op(|s| {
            s.console.line("Switched to account 2");
            Ok(())
        });
        assert_eq!(ok, Ok("Switched to account 2".into()));
        let err = core.op(|s| {
            s.console.err_line("detail");
            Err(Error::Config("No accounts are managed yet".into()))
        });
        assert_eq!(err, Err("No accounts are managed yet\ndetail".into()));
    }

    #[test]
    fn set_policy_rejects_bad_fields() {
        let (_tmp, core) = core();
        assert!(core.set_policy("1", "colour", &Value::Null).is_err());
        assert_eq!(
            core.set_policy("1", "disabled", &serde_json::json!("yes")),
            Err("disabled takes true or false".into())
        );
        assert!(core.switch("sideways").is_err());
    }

    #[test]
    fn auto_switch_choice_is_persisted_even_when_the_engine_cannot_start() {
        let (_tmp, core) = core();
        assert!(core.set_auto_switch(true, false).is_err());
        assert!(core.settings().auto_switch_enabled);
        let saved = TraySettings::load(&core.settings_path);
        assert!(saved.auto_switch_enabled);
        let ev = core.engine_view();
        assert!(ev.enabled && !ev.running);
        assert_eq!(ev.failure.as_deref(), Some("no engines in this test"));
        assert!(ev.attention);
    }

    #[test]
    fn view_reshapes_the_snapshot() {
        let (_tmp, core) = core();
        let now = core.now();
        let snap = snapshot(
            vec![
                account("1", "a@x.io", reading(10.0, 20.0, now)),
                account("2", "b@x.io", reading(1.0, 2.0, now)),
            ],
            Some("1"),
        );
        let v = core.view(&snap);
        assert_eq!(v.accounts.len(), 2);
        assert_eq!(v.candidates.len(), 1);
        assert_eq!(v.threshold, 90.0);
        assert_eq!(v.strategy, "best");
        assert!(!v.engine.enabled);
    }

    #[test]
    fn log_entries_are_bounded() {
        let (_tmp, core) = core();
        for i in 0..LOG_LIMIT + 5 {
            core.push_log(LogEntry::note(format!("{i}")));
        }
        let log = core.log_entries();
        assert_eq!(log.len(), LOG_LIMIT);
        assert_eq!(log[0].text, "5");
    }

    #[test]
    fn strip_ansi_removes_colour() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("\u{1b}[32mok\u{1b}[0m done"), "ok done");
    }
}
