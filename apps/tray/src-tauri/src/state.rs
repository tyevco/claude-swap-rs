//! The tray's state over one [`Switcher`]: the snapshot it shows, its
//! settings, the hosted engine, the Auto view's event log, and every account
//! operation the menu and the dashboard run. No Tauri types: `tray.rs` and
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
use crate::settings::{self, TraySettings};
use crate::view::{self, EngineView, SnapshotView};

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
}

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
        Ok(Core::with_switcher(env, Arc::new(switcher), out, err, None))
    }

    /// A core over `switcher`. `factory` builds engines; `None` builds the
    /// real [`AutoSwitchEngine`] from the current `autoswitch.*` settings.
    pub fn with_switcher(
        env: Env,
        switcher: Arc<Switcher>,
        out: Captured,
        err: Captured,
        factory: Option<Factory>,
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
            self.engine.restart()?;
        }
        Ok(())
    }

    // -- engine ---------------------------------------------------------------

    /// Turn auto-switch on or off (live engine), persisting the choice. A
    /// dry-run engine the Auto view runs is replaced either way.
    pub fn set_auto_switch(&self, enabled: bool, keep_watching: bool) -> Result<(), String> {
        self.update_settings(|s| s.auto_switch_enabled = enabled)?;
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
        if self.settings().auto_switch_enabled {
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
        EngineView {
            enabled: settings.auto_switch_enabled,
            running: status.running.is_some(),
            dry_run: status.running == Some(true),
            failure: status.failure,
            health,
            attention: attention && !live,
        }
    }

    /// The menu's first row.
    pub fn health(&self) -> (String, bool) {
        let s = self.settings();
        let live = self.engine.status().running == Some(false);
        format::health_label(
            s.auto_switch_enabled,
            live,
            format::active_usage_age(lock(&self.snapshot).as_ref(), self.now()),
            s.refresh_interval,
        )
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
        let store_only = self.engine.status().running.is_some() && !full;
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
        let core = Core::with_switcher(env, Arc::new(switcher), out, err, Some(factory));
        (tmp, core)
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
