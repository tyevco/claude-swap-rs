//! Test harness for the engine. Ports `tests/test_autoswitch.py`'s
//! `EngineHarness`, `FakeClock`, `_usage`, `_entry_for` and `_iso_at`.
//!
//! | Python | Here |
//! |---|---|
//! | `EngineHarness(temp_home, **settings)` | [`EngineHarness::new`] / [`EngineHarness::with`] (a settings edit) |
//! | `harness` fixture (accounts 1-3, 1 live) | [`EngineHarness::standard`] |
//! | `h.seed(num, email, expires_at=…)` | [`EngineHarness::seed`] / [`EngineHarness::seed_expiring`] |
//! | `h.tick_with_usage({...})` | [`EngineHarness::tick_with_usage`] (`U::pct(…)`, `U::val(json!)`, `U::sentinel(…)`, `U::none()`) |
//! | `h.tick_with_entries({...})` | [`EngineHarness::tick_with_entries`] |
//! | `patch.object(switcher, "usage_entries_by_account", side_effect=…)` | [`EngineHooks::set_entries`] |
//! | `patch.object(engine, "_freshen_target", …)` | [`EngineHooks::set_freshen`] |
//! | `patch("claude_swap.oauth.try_fetch_usage_for_account", …)` | `h.base.on_usage` / [`EngineHarness::on_usage`] (real collector) |
//! | `patch.object(engine._wake, "wait")` | [`EngineHooks::set_wait`] |
//! | `random.random` | [`EngineHooks::set_jitter`] |
//! | `h.events`, `h.kinds()`, `reasons` | [`EngineHarness::events`], [`EngineHarness::kinds`], [`EngineHarness::reasons`] |
//! | `h.state()` | [`EngineHarness::state`] |
//! | `h.clock.advance(s)` / `h.clock.now` | [`EngineHarness::advance`] / [`EngineHarness::now`] |

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::{AutoSwitchEngine, AutoSwitchEvent, EventKind, State, TickOutcome};
use crate::clock::FakeClock;
use crate::oauth::UsageOutcome;
use crate::settings::AutoSwitchSettings;
use crate::switcher::testkit::Harness;
use crate::switcher::{Switcher, UsageCall};
use crate::usage_store::UsageEntry;
use crate::{Platform, Result, pyjson};

pub(crate) type EntriesFn = Arc<
    dyn Fn(
            &AutoSwitchEngine,
            Option<&BTreeSet<String>>,
            bool,
        ) -> Result<BTreeMap<String, UsageEntry>>
        + Send
        + Sync,
>;
pub(crate) type FreshenFn = Arc<dyn Fn(&str, &str) -> &'static str + Send + Sync>;
pub(crate) type SwitchFn =
    Arc<dyn Fn(&AutoSwitchEngine, &str) -> Result<Option<Value>> + Send + Sync>;
pub(crate) type WaitFn = Arc<dyn Fn(&AutoSwitchEngine, f64) + Send + Sync>;

/// Stand-ins the Python suite gets from `patch.object`.
#[derive(Default)]
pub(crate) struct EngineHooks {
    entries: Mutex<Option<EntriesFn>>,
    freshen: Mutex<Option<FreshenFn>>,
    switch: Mutex<Option<SwitchFn>>,
    wait: Mutex<Option<WaitFn>>,
    jitter: Mutex<Option<f64>>,
}

impl EngineHooks {
    pub(crate) fn entries(&self) -> Option<EntriesFn> {
        self.entries.lock().unwrap().clone()
    }
    pub(crate) fn freshen(&self) -> Option<FreshenFn> {
        self.freshen.lock().unwrap().clone()
    }
    pub(crate) fn switch(&self) -> Option<SwitchFn> {
        self.switch.lock().unwrap().clone()
    }
    pub(crate) fn wait(&self) -> Option<WaitFn> {
        self.wait.lock().unwrap().clone()
    }
    pub(crate) fn jitter(&self) -> Option<f64> {
        *self.jitter.lock().unwrap()
    }
    /// Replace `usage_entries_by_account` (`None` restores the real one).
    pub(crate) fn set_entries(&self, f: Option<EntriesFn>) {
        *self.entries.lock().unwrap() = f;
    }
    pub(crate) fn set_freshen(&self, f: Option<FreshenFn>) {
        *self.freshen.lock().unwrap() = f;
    }
    pub(crate) fn set_switch(&self, f: Option<SwitchFn>) {
        *self.switch.lock().unwrap() = f;
    }
    pub(crate) fn set_wait(&self, f: Option<WaitFn>) {
        *self.wait.lock().unwrap() = f;
    }
    pub(crate) fn set_jitter(&self, j: Option<f64>) {
        *self.jitter.lock().unwrap() = j;
    }
}

/// The Python harness's clock start.
pub(crate) const T0: f64 = 1_000_000.0;

/// `_iso_at(epoch)`: the ISO-Z string a window's `resets_at` carries.
pub(crate) fn iso_at(epoch: f64) -> String {
    let micros = (epoch * 1e6).round() as i64;
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp_micros(micros).unwrap();
    if dt.timestamp_subsec_micros() == 0 {
        dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        dt.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
    }
}

/// `_usage(pct, resets_at)`: a 5h window at `pct` and a 7d window at 0.
pub(crate) fn usage(pct: f64, resets_at: Option<&str>) -> Value {
    let mut window = json!({"pct": pct});
    if let Some(r) = resets_at {
        window["resets_at"] = json!(r);
    }
    json!({"five_hour": window, "seven_day": {"pct": 0.0}})
}

/// One account's scripted decision value (`_entry_for`'s input).
#[derive(Debug, Clone)]
pub(crate) enum U {
    Val(Value),
    Sentinel(String),
    None,
}

impl U {
    pub(crate) fn pct(pct: f64) -> U {
        U::Val(usage(pct, None))
    }
    pub(crate) fn pct_at(pct: f64, resets_at: &str) -> U {
        U::Val(usage(pct, Some(resets_at)))
    }
    pub(crate) fn val(v: Value) -> U {
        U::Val(v)
    }
    pub(crate) fn sentinel(s: &str) -> U {
        U::Sentinel(s.into())
    }
}

/// `_entry_for(value, now)`: the store entry a live fetch would have made.
pub(crate) fn entry_for(value: &U, now: f64) -> UsageEntry {
    match value {
        U::Val(v) => UsageEntry {
            last_good: Some(v.clone()),
            fetched_at: Some(now),
            age_s: Some(0.0),
            ..Default::default()
        },
        U::Sentinel(s) => UsageEntry {
            sentinel: Some(s.clone()),
            ..Default::default()
        },
        U::None => UsageEntry::default(),
    }
}

/// Seeded switcher + engine + captured events, on the Linux file backend.
pub(crate) struct EngineHarness {
    pub(crate) base: Harness,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) sw: Arc<Switcher>,
    pub(crate) settings: AutoSwitchSettings,
    pub(crate) events: Arc<Mutex<Vec<AutoSwitchEvent>>>,
    pub(crate) engine: AutoSwitchEngine,
}

impl EngineHarness {
    /// `EngineHarness(temp_home)` with default settings.
    pub(crate) fn new() -> Self {
        Self::with(|_| {})
    }

    /// `EngineHarness(temp_home, **settings)`: `edit` adjusts the defaults.
    pub(crate) fn with(edit: impl FnOnce(&mut AutoSwitchSettings)) -> Self {
        let clock = Arc::new(FakeClock::at(
            SystemTime::UNIX_EPOCH + Duration::from_secs_f64(T0),
        ));
        let c = clock.clone();
        let base = Harness::with_env(Platform::Linux, move |env| env.with_clock(c));
        base.init();
        let sw = Arc::new(base.switcher());
        // Profile lookups are a network call; "probe failed" is inert here.
        sw.hooks.set_profile(Arc::new(|_| None));
        let mut settings = AutoSwitchSettings::default();
        edit(&mut settings);
        let events = Arc::new(Mutex::new(Vec::new()));
        let engine = Self::build(&sw, &settings, &events, false);
        EngineHarness {
            base,
            clock,
            sw,
            settings,
            events,
            engine,
        }
    }

    /// The `harness` fixture: accounts 1-3 (a@, b@, c@), 1 live.
    pub(crate) fn standard() -> Self {
        Self::standard_with(|_| {})
    }

    pub(crate) fn standard_with(edit: impl FnOnce(&mut AutoSwitchSettings)) -> Self {
        let h = Self::with(edit);
        h.seed(1, "a@example.com");
        h.seed(2, "b@example.com");
        h.seed(3, "c@example.com");
        h.make_live("a@example.com", 1);
        h
    }

    fn build(
        sw: &Arc<Switcher>,
        settings: &AutoSwitchSettings,
        events: &Arc<Mutex<Vec<AutoSwitchEvent>>>,
        dry_run: bool,
    ) -> AutoSwitchEngine {
        let sink = events.clone();
        AutoSwitchEngine::new(
            sw.clone(),
            settings.clone(),
            move |e| sink.lock().unwrap().push(e.clone()),
            dry_run,
            None,
        )
    }

    /// `h._make_engine(**kwargs)` sharing this harness's events.
    pub(crate) fn make_engine(&self, dry_run: bool) -> AutoSwitchEngine {
        Self::build(&self.sw, &self.settings, &self.events, dry_run)
    }

    /// Rebuild the engine with new settings (Python mutates
    /// `h.settings` and calls `h._make_engine()`).
    pub(crate) fn reconfigure(&mut self, edit: impl FnOnce(&mut AutoSwitchSettings)) {
        edit(&mut self.settings);
        self.engine = Self::build(&self.sw, &self.settings, &self.events, false);
    }

    pub(crate) fn rebuild(&mut self, dry_run: bool) {
        self.engine = Self::build(&self.sw, &self.settings, &self.events, dry_run);
    }

    /// `h.seed(num, email)`.
    pub(crate) fn seed(&self, num: i64, email: &str) {
        self.base.seed(num, email);
    }

    /// `h.seed(num, email, expires_at=…)`: the stored token expires at
    /// `expires_at` (epoch milliseconds).
    pub(crate) fn seed_expiring(&self, num: i64, email: &str, expires_at: i64) {
        self.base.seed(num, email);
        self.sw
            .write_account_credentials(
                &num.to_string(),
                email,
                &pyjson::dumps(&json!({"claudeAiOauth": {
                    "accessToken": format!("sk-{num}"),
                    "refreshToken": format!("rt-{num}"),
                    "expiresAt": expires_at,
                }})),
            )
            .unwrap();
    }

    /// `h.make_live(email, num)`.
    pub(crate) fn make_live(&self, email: &str, num: i64) {
        self.base.make_live(email, num);
    }

    /// Mark an account as a fallback one.
    pub(crate) fn mark_fallback(&self, num: i64) {
        let mut data = self.base.seq();
        data["accounts"][num.to_string()]["fallback"] = json!(true);
        self.sw.write_json(&self.sw.sequence_file, &data).unwrap();
    }

    /// Set a sequence record field directly (`threshold`, `priority`,
    /// `disabled`).
    pub(crate) fn set_record(&self, num: i64, key: &str, value: Value) {
        let mut data = self.base.seq();
        data["accounts"][num.to_string()][key] = value;
        self.sw.write_json(&self.sw.sequence_file, &data).unwrap();
    }

    pub(crate) fn now(&self) -> f64 {
        crate::oauth::epoch_secs(self.base.env.clock.now())
    }

    pub(crate) fn advance(&self, seconds: f64) {
        self.clock.advance(Duration::from_secs_f64(seconds));
    }

    /// Serve `entries` for every `usage_entries_by_account` call, recording
    /// each call's `fetch` set.
    pub(crate) fn serve_entries(
        &self,
        entries: BTreeMap<String, UsageEntry>,
    ) -> Arc<Mutex<Vec<Option<BTreeSet<String>>>>> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        self.engine
            .hooks
            .set_entries(Some(Arc::new(move |_, fetch, _| {
                seen.lock().unwrap().push(fetch.cloned());
                Ok(entries.clone())
            })));
        calls
    }

    /// `h.tick_with_usage({...})`.
    pub(crate) fn tick_with_usage(&self, usage: &[(&str, U)]) -> TickOutcome {
        let now = self.now();
        let entries = usage
            .iter()
            .map(|(n, v)| ((*n).to_owned(), entry_for(v, now)))
            .collect();
        self.tick_with_entries(entries)
    }

    /// `h.tick_with_entries({...})`.
    pub(crate) fn tick_with_entries(&self, entries: BTreeMap<String, UsageEntry>) -> TickOutcome {
        self.serve_entries(entries);
        let outcome = self.engine.tick();
        self.engine.hooks.set_entries(None);
        outcome
    }

    /// Answer every real usage request (`oauth.try_fetch_usage_for_account`).
    pub(crate) fn on_usage(
        &self,
        f: impl Fn(&Switcher, &UsageCall<'_>) -> UsageOutcome + Send + Sync + 'static,
    ) {
        self.sw.hooks.set_usage(Arc::new(f));
    }

    /// The live login's account number.
    pub(crate) fn active_number(&self) -> Option<i64> {
        self.base.seq()["activeAccountNumber"].as_i64()
    }

    pub(crate) fn events(&self) -> Vec<AutoSwitchEvent> {
        self.events.lock().unwrap().clone()
    }

    pub(crate) fn clear_events(&self) {
        self.events.lock().unwrap().clear();
    }

    pub(crate) fn kinds(&self) -> Vec<&'static str> {
        self.events().iter().map(|e| e.kind_name()).collect()
    }

    /// The no-switch reasons, in order.
    pub(crate) fn reasons(&self) -> Vec<String> {
        self.events()
            .iter()
            .filter_map(|e| e.reason().map(str::to_owned))
            .collect()
    }

    /// The `switch` events' `(trigger, to number)`.
    pub(crate) fn switches(&self) -> Vec<(String, i64)> {
        self.events()
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Switch { trigger, to, .. } => Some((
                    trigger.clone(),
                    to.as_ref()
                        .and_then(|t| t.get("number"))
                        .and_then(Value::as_i64)
                        .unwrap_or(-1),
                )),
                _ => None,
            })
            .collect()
    }

    /// `h.state()`.
    pub(crate) fn state(&self) -> State {
        self.engine.read_state()
    }
}
