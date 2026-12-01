//! Auto-switch engine: poll usage, switch accounts before they hit rate
//! limits. Ports `autoswitch.py` (`AutoSwitchEngine`).
//!
//! [`AutoSwitchEngine`] is UI-agnostic: no printing, no argument parsing. It
//! composes a [`Switcher`], evaluates a threshold policy each
//! [`AutoSwitchEngine::tick`], and reports everything through typed
//! [`AutoSwitchEvent`]s handed to an `on_event` callback; the CLI renders them
//! as human lines or JSON lines, and any other frontend (a dashboard, the
//! menu bar) can consume the same stream. A tick never fails outward: an error
//! becomes an `error` event and [`TickOutcome::Error`].
//!
//! Policy in one paragraph: when any of the active account's usage windows
//! (5h, 7d, and the per-model windows named by `settings.model`) reaches its
//! own switch line (that account's **effective threshold**: its per-account
//! override where one is set, otherwise `settings.threshold`; or
//! `settings.weekly_threshold` for the windows that reset weekly once that is
//! set), switch to the candidate with the most headroom measured against its
//! own lines (see [`crate::lines`]; with one line it is plain `100 - max
//! pct`), proactively, so the old account is still valid while a running
//! Claude Code picks the new one up (this is what makes the macOS ~30 s
//! Keychain cache latency harmless). Candidates must sit below every one of
//! their lines and beat the active account by `hysteresis_pct` points so two
//! accounts hovering at a line never ping-pong, and a `cooldown_seconds` floor
//! bounds the switch rate (bypassed only when the active account is hard at
//! its limit). Physical questions (exhausted, at its limit, when does quota
//! return) read the raw percentages. Before activation the target's token is
//! *freshened* (refreshed if it expires within 10 minutes, twice Claude
//! Code's refresh buffer, so a running Claude Code's under-lock re-read sees a
//! fresh token and aborts its own refresh); a target whose refresh token is
//! dead is quarantined instead of activated. When the active account's own
//! usage is unreadable for `unhealthy_ticks` consecutive ticks, the engine
//! fails over to any healthy candidate. When a 429 keeps the active account's
//! usage from being refreshed, the engine instead leaves only for an account
//! it has just measured with room to spare ([`active_reading_blind`]).
//!
//! ## Fallback accounts
//!
//! An account marked `fallback` ([`Switcher::fallback_account_numbers`]) is
//! a last resort. Candidates are the primary accounts
//! ([`Switcher::primary_switchable_account_numbers`]); fallback accounts are
//! ranked only when a move is forced (`at-limit`, `failover`, `proactive`,
//! `active-stale`, and under `priority-consume-first` any trigger while the
//! active account is not usable) and the primary ranking comes back empty, or
//! every primary target fails freshening. They come before API-key accounts,
//! and never for a below-the-line `consume-first` or `priority` nudge. An
//! active fallback account that is below its own lines is left as soon as
//! the cooldown allows, under the trigger `fallback-return`, for a primary
//! that lands as an `active-stale` move lands: below its own lines with the
//! hysteresis margin of room, with no "better than the active" margin and no
//! sooner-reset test; with none it stays (`staying-on-fallback`). Over its
//! own lines it escapes like any other account. An idle fallback account is
//! polled at the disabled accounts' slow rate and is never escalated; the
//! tick that admits it fetches it. Its threshold counts toward the poll
//! cadence's minimum only while it is active, and it never wins a priority
//! tie.
//!
//! Cooldown, quarantine and the health counters persist in
//! `<backup_root>/autoswitch_state.json` (so cron-driven `cswap auto --once`
//! ticks behave across processes), mutated read-modify-write under a
//! dedicated file lock.
//!
//! Submodules: [`events`] (the event stream), [`rank`] (the rankings and the
//! no-return bar), [`collect`] (adaptive usage scheduling).

pub mod collect;
pub mod events;
pub mod rank;

#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::clock::Clock;
use crate::json_output::USAGE_TOKEN_EXPIRED;
use crate::lines::BindingWindow;
use crate::locking::{DEFAULT_TIMEOUT, FileLock};
use crate::models::AccountPolicy;
use crate::oauth::{self, Identity};
use crate::poll_policy::{self, RESET_SLACK_S};
use crate::settings::{
    AutoSwitchSettings, atomic_write_json, log_unrecognized_keys, parse_model_names,
};
use crate::switcher::Switcher;
use crate::usage_store::{STALE_OK_S, UsageEntry};
use crate::{Error, Result};

pub use events::{AutoSwitchEvent, EventKind};
pub use rank::{
    all_above_margin_met, binding_recovery_ts, every_account_above_threshold,
    every_candidate_above_threshold, reading_verified, seven_day_reset_ts,
};

use collect::{Collected, headroom_by_account, usage_of};
use rank::{LandingArgs, PriorityArgs, RankArgs};

pub const STATE_FILENAME: &str = "autoswitch_state.json";
pub const STATE_SCHEMA_VERSION: i64 = 1;

/// Systemic freshen refusals and their remedies, MOST ACTIONABLE FIRST.
/// Deterministic conditions every candidate hits identically, so the tick
/// reports one of them, and the order decides which: reporting the wrong one
/// is how a cause needing a human hides behind one that clears itself.
/// `store-unmirrored` and `invalid_client` stay until somebody unsets an
/// environment variable or fixes a client registration, `stash-unreadable`
/// until they unlock a keychain, fix a mode or purge the row; `consume-busy`
/// is gone by the next pass.
pub const SYSTEMIC_MESSAGES: &[(&str, &str)] = &[
    (
        "store-unmirrored",
        "CLAUDE_SECURESTORAGE_CONFIG_DIR is set — unset it or run cswap from a normal shell",
    ),
    (
        "invalid_client",
        "cswap's OAuth client was rejected — systemic, not this account",
    ),
    (
        "stash-unreadable",
        "a stashed successor is unreadable — unlock the keychain or fix the file, then retry; \
         `cswap unclaimed` inspects it",
    ),
    (
        "consume-busy",
        "another cswap surface holds the slot — retries next pass",
    ),
];

fn systemic_rank(status: &str) -> Option<usize> {
    SYSTEMIC_MESSAGES.iter().position(|(s, _)| *s == status)
}

/// Freshen targets whose access token expires within this window: twice
/// Claude Code's own 5-minute refresh buffer, so its post-lock "abort refresh
/// if not expired" re-read holds with margin after our swap.
pub const FRESHEN_BUFFER_MS: f64 = 10.0 * 60.0 * 1000.0;

/// Sleep cap around a known quota reset: the exhausted-account poll cadence,
/// since providers can grant quota before the reported reset and a long
/// engine sleep must not suppress the fetch that discovers it.
pub const MAX_SLEEP_S: f64 = poll_policy::EXHAUSTED_INTERVAL_S;
pub const NO_RESET_FALLBACK_S: f64 = 300.0;

/// Idle-hold cap (elapsed, not ticks: the hold itself slows the cadence to
/// [`NO_RESET_FALLBACK_S`]). An owned-and-expired token normally means Claude
/// Code is idle and will self-heal on next use, but a *dead* refresh token
/// with an active user would look identical forever, so after this long the
/// engine falls back to normal unhealthy counting.
pub const IDLE_HOLD_MAX_S: f64 = 30.0 * 60.0;

/// Margin on the reset axis for the no-return bar's release: the account we
/// left counts as recovered only once its binding reset has moved at least
/// this much nearer, comfortably longer than one poll cycle, so measurement
/// jitter on a reset timestamp cannot release the bar.
pub const RECOVERY_HYSTERESIS_S: f64 = 300.0;

/// How near a peer's binding reset must be for the failover release to trust
/// it when the active's own reset reads unknown. A 5h window can be up to 5h
/// from resetting, so 4h keeps most of a five-hour cycle inside it.
pub const RECOVERY_HORIZON_S: f64 = 4.0 * 3600.0;

/// Anti-flap margin when every account is over its own switch lines, as a
/// RATIO: strictly-more is no margin at all (one point moves the engine, the
/// target burns it back, and it ping-pongs). Capped at [`SPENT_HEADROOM_PCT`]
/// points ([`all_above_margin_met`]).
pub const HORIZON_HEADROOM_RATIO: f64 = 2.0;

/// A headroom edge smaller than this is noise: a point is under ten minutes
/// of work, less than two poll intervals. It caps the anti-flap margin, and
/// the no-return bar's release asks the account we left to have gained at
/// least this much.
pub const SPENT_HEADROOM_PCT: f64 = 3.0;

/// Triggers the cooldown holds back. The escapes (`at-limit`, `failover`)
/// are never held.
const COOLDOWN_TRIGGERS: &[&str] = &[
    "proactive",
    "consume-first",
    "priority",
    "active-stale",
    "fallback-return",
];

/// Outcome of one evaluation tick; [`TickOutcome::exit_code`] is the
/// `--once` exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    Switched,
    Error,
    NoAction,
    /// Wanted to switch but no viable target, or all exhausted.
    Blocked,
}

impl TickOutcome {
    /// `0` switched, `1` error, `2` nothing to do, `3` blocked.
    pub fn exit_code(self) -> i32 {
        match self {
            TickOutcome::Switched => 0,
            TickOutcome::Error => 1,
            TickOutcome::NoAction => 2,
            TickOutcome::Blocked => 3,
        }
    }
}

/// A percentage for display, as configured: 85.555555 stays itself (never a
/// rounded "85.5556") and 99.9 never becomes a lying "100" the way `.0f`
/// renders it. Ten significant digits still absorb float noise in computed
/// utilizations (`100.0 - headroom`). Displayed comparisons must format BOTH
/// sides with this helper.
pub fn pct_label(value: f64) -> String {
    crate::pyjson::format_g_precision(value, 10)
}

/// The below-threshold hold, quoting the comparison the engine made: the
/// binding window's own pct against its own line ("7d 93% < 97%").
fn below_line_detail(
    binding: Option<&BindingWindow>,
    active_headroom: f64,
    threshold: f64,
) -> String {
    match binding {
        None => format!(
            "{}% < {}%",
            pct_label(100.0 - active_headroom),
            pct_label(threshold)
        ),
        Some(b) => format!("{} {}% < {}%", b.label, pct_label(b.pct), pct_label(b.line)),
    }
}

/// One account's decision value: a usage reading, a sentinel ("token
/// expired", "api key"), or unknown.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    Usage(Value),
    Sentinel(String),
    Unknown,
}

impl Reading {
    pub fn of(entry: &UsageEntry) -> Reading {
        match entry.decision_value() {
            Some(crate::usage_store::Decision::Usage(v)) => Reading::Usage(v.clone()),
            Some(crate::usage_store::Decision::Sentinel(s)) => Reading::Sentinel(s.to_owned()),
            None => Reading::Unknown,
        }
    }

    /// The reading, when it is one.
    pub fn dict(&self) -> Option<&Value> {
        match self {
            Reading::Usage(v) if v.is_object() => Some(v),
            _ => None,
        }
    }
}

/// Decision values per account number.
pub type Usage = BTreeMap<String, Reading>;
/// Headroom per account number (`None` = unknown).
pub type Headroom = BTreeMap<String, Option<f64>>;
/// Per-account policy by account number.
pub type Policies = BTreeMap<String, AccountPolicy>;
/// `autoswitch_state.json`.
pub type State = Map<String, Value>;

/// One account's reading in `usage`, when it is one.
pub(crate) fn dict<'a>(usage: &'a Usage, num: &str) -> Option<&'a Value> {
    usage.get(num).and_then(Reading::dict)
}

/// Effective switch threshold per account number, total by construction:
/// every account with a per-account override maps to it; every other
/// account, including one not in the fleet at all, reads the global
/// `autoswitch.threshold`.
#[derive(Debug, Clone, PartialEq)]
pub struct ThresholdMap {
    pub overrides: BTreeMap<String, f64>,
    pub default: f64,
}

impl ThresholdMap {
    pub fn new(overrides: BTreeMap<String, f64>, default: f64) -> Self {
        ThresholdMap { overrides, default }
    }

    pub fn get(&self, num: &str) -> f64 {
        self.overrides.get(num).copied().unwrap_or(self.default)
    }
}

/// Whether a 429 is keeping the ACTIVE account's usage from being read.
///
/// True while the account's usage refresh is being refused with a 429 and
/// the reading it left behind is older than `STALE_OK_S`, or there is none.
///
/// The store keeps such a reading decision-trusted until its window resets,
/// because usage only rises within a window: the reading is a lower bound. A
/// lower bound can show that an account has reached its line; it cannot show
/// that it is still below it, and the active account is the one being spent
/// while its refresh is refused (#208: a frozen 70% under a 90 line while the
/// account stood at 96%). So at or over a line the engine acts on it; below
/// every line the tick counts toward `unhealthy_ticks` and then leaves under
/// `active-stale`, after the cooldown and only for an account it has just
/// measured with room. One 429 starts the count: a `Retry-After: 3600` is a
/// 75-minute backoff, so waiting for a second refusal would wait that long.
/// A reading another machine hands over (`cswap import-usage`) is being
/// refreshed there, so it is not blind.
pub fn active_reading_blind(entry: Option<&UsageEntry>, now: f64) -> bool {
    entry.is_some_and(|e| {
        e.sentinel.is_none()
            && e.last_error.as_deref() == Some("http-429")
            && e.age_s.is_none_or(|age| age > STALE_OK_S)
            && !e.held(now)
    })
}

/// What the engine last knew of a blind active account, for the events that
/// explain a hold or a move.
fn blind_detail(binding: Option<&BindingWindow>, entry: Option<&UsageEntry>) -> String {
    match (binding, entry.and_then(|e| e.age_s)) {
        (Some(b), Some(age)) => format!(
            "{} {}% read {}m ago, usage refresh rate-limited",
            b.label,
            pct_label(b.pct),
            (age / 60.0).round_ties_even() as i64
        ),
        _ => "no current reading, usage refresh rate-limited".into(),
    }
}

/// `{"number": int, "email": ...}`.
fn account_ref(number: &str, email: &str) -> Value {
    json!({"number": number.parse::<i64>().ok(), "email": email})
}

/// An epoch as `isoformat()` of a UTC datetime, `+00:00` spelled `Z`
/// (microseconds only when non-zero).
fn iso_utc(epoch: f64) -> String {
    let dt =
        DateTime::<Utc>::from_timestamp_micros((epoch * 1e6).round() as i64).unwrap_or_default();
    if dt.timestamp_subsec_micros() == 0 {
        dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        dt.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
    }
}

/// An epoch to the second (`isoformat(timespec="seconds")`), `Z` for UTC.
fn iso_utc_seconds(epoch: f64) -> String {
    DateTime::<Utc>::from_timestamp(epoch.floor() as i64, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// The engine's per-tick and cross-tick counters.
#[derive(Debug, Clone, Default)]
pub(crate) struct Runtime {
    pub unhealthy_ticks: i64,
    pub health_account: Option<String>,
    /// A known-reset sleep target, set per tick.
    pub sleep_until_ts: Option<f64>,
    /// Whether a BLOCKED outcome is static enough (truly exhausted, no
    /// candidates) to wait longer than the normal interval; per tick.
    pub blocked_wait_long: bool,
    /// Idle-hold: the active token expired while Claude Code owns it (and is
    /// therefore idle), so crawl instead of counting unhealthy ticks. Survives
    /// across ticks (elapsed-time cap).
    pub idle_hold_since: Option<f64>,
    pub idle_hold_slow: bool,
    /// The one-shot `autoswitch.model` typo guard has run.
    pub model_check_done: bool,
}

type EventSink = Box<dyn Fn(&AutoSwitchEvent) + Send + Sync>;

/// Threshold-policy auto-switcher over a [`Switcher`].
///
/// `on_event` receives every [`AutoSwitchEvent`]. The clock is the switcher
/// environment's wall clock (persisted cooldown timestamps must survive
/// processes). [`AutoSwitchEngine::stop`], [`AutoSwitchEngine::wake`] and
/// [`AutoSwitchEngine::apply_threshold`] may be called from another thread
/// while [`AutoSwitchEngine::run_loop`] runs.
pub struct AutoSwitchEngine {
    pub switcher: Arc<Switcher>,
    settings: Mutex<AutoSwitchSettings>,
    /// Model(s) whose per-model weekly limit also binds the switch decision
    /// (empty = account-wide 5h/7d only), parsed once and passed everywhere
    /// usage windows are read, so decisions, cadence and reset scheduling see
    /// the same axes.
    pub(crate) models: Vec<String>,
    on_event: EventSink,
    pub dry_run: bool,
    pub state_path: PathBuf,
    pub(crate) clock: Arc<dyn Clock>,
    stopped: AtomicBool,
    woken: Mutex<bool>,
    wake_cv: Condvar,
    pub(crate) rt: Mutex<Runtime>,
    #[cfg(test)]
    pub(crate) hooks: testkit::EngineHooks,
}

impl std::fmt::Debug for AutoSwitchEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoSwitchEngine")
            .field("state_path", &self.state_path)
            .field("dry_run", &self.dry_run)
            .finish_non_exhaustive()
    }
}

/// Outcome of trying an ordered list of targets.
enum Attempt {
    Done(TickOutcome),
    Fell {
        systemic: Option<&'static str>,
        transient: bool,
    },
}

/// The fixed inputs of one tick's ranking.
struct TickCtx<'a> {
    trigger: &'a str,
    settings: &'a AutoSwitchSettings,
    thresholds: &'a ThresholdMap,
    policies: &'a Policies,
    current: &'a str,
    state: &'a State,
    priority_mode: bool,
    consume_first: bool,
    /// The active account is a primary account (wins priority ties).
    active_enabled: bool,
}

/// One snapshot a ranking reads.
struct Snap {
    entries: BTreeMap<String, UsageEntry>,
    usage: Usage,
    headroom: Headroom,
    active_headroom: Option<f64>,
    now: f64,
}

impl Snap {
    fn new(
        entries: BTreeMap<String, UsageEntry>,
        models: &[String],
        current: &str,
        now: f64,
    ) -> Snap {
        let usage = usage_of(&entries);
        let headroom = headroom_by_account(&usage, models);
        let active_headroom = headroom.get(current).copied().flatten();
        Snap {
            entries,
            usage,
            headroom,
            active_headroom,
            now,
        }
    }
}

impl AutoSwitchEngine {
    /// An engine over `switcher`. `state_path` defaults to
    /// `<backup_root>/autoswitch_state.json`.
    pub fn new(
        switcher: Arc<Switcher>,
        settings: AutoSwitchSettings,
        on_event: impl Fn(&AutoSwitchEvent) + Send + Sync + 'static,
        dry_run: bool,
        state_path: Option<PathBuf>,
    ) -> Self {
        let models = parse_model_names(settings.model.as_deref());
        let state_path = state_path.unwrap_or_else(|| switcher.backup_dir.join(STATE_FILENAME));
        let clock = switcher.env.clock.clone();
        let engine = AutoSwitchEngine {
            switcher,
            models: models.clone(),
            on_event: Box::new(on_event),
            dry_run,
            state_path,
            clock,
            stopped: AtomicBool::new(false),
            woken: Mutex::new(false),
            wake_cv: Condvar::new(),
            rt: Mutex::new(Runtime {
                model_check_done: models.is_empty(),
                ..Runtime::default()
            }),
            settings: Mutex::new(settings),
            #[cfg(test)]
            hooks: Default::default(),
        };
        // Poll plans written by the collector must key on the lines the
        // engine decides with (CLI overrides included). The fleet MINIMUM,
        // not the global: urgent mode fires at `pct >= threshold - 15`, so
        // the lowest line decides when collection must already be tight.
        engine.pin_poll_inputs(None);
        engine
    }

    /// The settings a tick snapshots.
    pub fn settings(&self) -> AutoSwitchSettings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn now(&self) -> f64 {
        oauth::epoch_secs(self.clock.now())
    }

    fn now_iso(&self) -> String {
        iso_utc_seconds(self.now())
    }

    pub(crate) fn emit(&self, kind: EventKind) {
        let event = AutoSwitchEvent {
            ts: self.now_iso(),
            kind,
        };
        (self.on_event)(&event);
    }

    fn no_switch(&self, reason: &str, detail: impl Into<String>) {
        self.emit(EventKind::NoSwitch {
            reason: reason.into(),
            detail: detail.into(),
        });
    }

    pub(crate) fn runtime(&self) -> MutexGuard<'_, Runtime> {
        self.rt.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The store-backed usage entries (see
    /// [`Switcher::usage_entries_by_account`]).
    pub(crate) fn entries(
        &self,
        fetch: Option<&BTreeSet<String>>,
        scheduled: bool,
    ) -> Result<BTreeMap<String, UsageEntry>> {
        #[cfg(test)]
        if let Some(f) = self.hooks.entries() {
            return f(self, fetch, scheduled);
        }
        self.switcher.usage_entries_by_account(fetch, scheduled)
    }

    // -- state file ----------------------------------------------------------

    fn state_lock(&self) -> Result<FileLock> {
        let dir = self
            .state_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_default();
        FileLock::hold(
            &self.switcher.env,
            &dir.join(".autoswitch_state.lock"),
            DEFAULT_TIMEOUT,
        )
    }

    /// `autoswitch_state.json`, or empty when missing or unreadable.
    pub fn read_state(&self) -> State {
        std::fs::read(&self.state_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// Read-modify-write the state file under its lock; returns the new state.
    ///
    /// The lock keeps two concurrent engines (a loop and a cron `--once`)
    /// from overwriting each other's quarantine and cooldown updates. Never
    /// called while any other lock is held.
    pub fn mutate_state(&self, mutator: impl FnOnce(&mut State)) -> Result<State> {
        let _lock = self.state_lock()?;
        let mut state = self.read_state();
        state.insert("schemaVersion".into(), json!(STATE_SCHEMA_VERSION));
        mutator(&mut state);
        atomic_write_json(&self.switcher.env, &self.state_path, &state)?;
        Ok(state)
    }

    // -- quarantine ------------------------------------------------------------

    pub(crate) fn quarantine(&self, number: &str, email: &str, reason: &str) -> Result<()> {
        let creds = self.switcher.read_account_credentials(number, email);
        let fingerprint = if creds.is_empty() {
            None
        } else {
            oauth::credential_fingerprint(&creds)
        };
        let at = self.now_iso();
        self.mutate_state(|state| {
            let q = state
                .entry("quarantine")
                .or_insert_with(|| Value::Object(Map::new()));
            if !q.is_object() {
                *q = Value::Object(Map::new());
            }
            q.as_object_mut().unwrap().insert(
                number.into(),
                json!({
                    "email": email,
                    "reason": reason,
                    "at": at,
                    "refreshTokenFingerprint": fingerprint,
                }),
            );
        })?;
        self.emit(EventKind::Quarantined {
            number: number.into(),
            email: email.into(),
            reason: reason.into(),
        });
        Ok(())
    }

    /// Drop quarantine entries whose credential was replaced since.
    ///
    /// A changed refresh-token fingerprint (or a removed/re-added slot) means
    /// the user logged in again and re-captured the account: the dead lineage
    /// is gone, so it re-enters rotation.
    fn release_recovered_quarantines(&self, state: State) -> Result<State> {
        let Some(Value::Object(quarantine)) = state.get("quarantine") else {
            return Ok(state);
        };
        let mut to_release: Vec<(String, String, &str)> = Vec::new();
        for (number, entry) in quarantine {
            let recorded_email = entry.get("email").and_then(Value::as_str);
            let email_now = self.switcher.account_email(number)?;
            if email_now.is_empty() || Some(email_now.as_str()) != recorded_email {
                to_release.push((
                    number.clone(),
                    recorded_email.unwrap_or("").to_owned(),
                    "account-replaced",
                ));
                continue;
            }
            let creds = self.switcher.read_account_credentials(number, &email_now);
            let fingerprint = if creds.is_empty() {
                None
            } else {
                oauth::credential_fingerprint(&creds)
            };
            let recorded = entry
                .get("refreshTokenFingerprint")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if fingerprint != recorded {
                to_release.push((number.clone(), email_now, "credentials-replaced"));
            }
        }
        if to_release.is_empty() {
            return Ok(state);
        }
        let state = self.mutate_state(|s| {
            if let Some(Value::Object(q)) = s.get_mut("quarantine") {
                for (number, _, _) in &to_release {
                    q.remove(number);
                }
            }
        })?;
        for (number, email, reason) in to_release {
            self.emit(EventKind::Unquarantined {
                number,
                email,
                reason: reason.into(),
            });
        }
        Ok(state)
    }

    // -- freshening ------------------------------------------------------------

    /// Ensure a candidate's stored token outlives Claude Code's 5-minute
    /// refresh buffer before it is activated.
    ///
    /// Returns `ok`, `invalid_grant` (dead lineage: quarantine),
    /// `identity-conflict` (alive but authenticates as a different account:
    /// quarantine, do not activate), `transient` (network trouble: try again
    /// next tick), `skip-live-session` or `skip-live-login` (a live session or
    /// the live login already holds this slot's grant), or one of the
    /// systemic kinds ([`SYSTEMIC_MESSAGES`]). Only ever touches the slot's
    /// *backup*; the active credential belongs to Claude Code. The refresh
    /// goes through [`Switcher::consume_backup_grant`], which serializes
    /// every backup refresh-token POST per slot, re-reads under the slot
    /// lock, consults the session profile and persists by fingerprint CAS, so
    /// a freshen racing the collector cannot double-consume one grant.
    pub(crate) fn freshen_target(&self, number: &str, email: &str) -> Result<&'static str> {
        #[cfg(test)]
        if let Some(f) = self.hooks.freshen() {
            return Ok(f(number, email));
        }
        if self.switcher.account_kind_for(number)? == "api_key" {
            return Ok("ok"); // API keys don't expire or refresh
        }
        if !self
            .switcher
            .live_session_pids_for(number, email)
            .is_empty()
        {
            // A live `cswap run` session owns this account's token in its own
            // profile. Activating it as the default login too would put one
            // rotating refresh token in two config dirs, and its quota is
            // already being consumed by that session.
            return Ok("skip-live-session");
        }
        let creds = self.switcher.read_account_credentials(number, email);
        if creds.is_empty() {
            return Ok("transient");
        }
        let Some(data) = oauth::extract_oauth_data(&creds) else {
            return Ok("invalid_grant");
        };
        let near_expiry = data
            .get("expiresAt")
            .and_then(Value::as_f64)
            .is_some_and(|expires_at| self.now() * 1000.0 + FRESHEN_BUFFER_MS >= expires_at);
        if !near_expiry {
            return Ok("ok");
        }
        let outcome = self.switcher.consume_backup_grant(number, email, &creds);
        if outcome.error.is_none()
            && outcome
                .credentials
                .as_deref()
                .is_some_and(|c| !c.is_empty())
        {
            // The gate already persisted the successor (or adopted a racing
            // writer's newer lineage) under its own lock.
            if self.note_token_identity(number, outcome.token_account.as_ref()) {
                // The slot's credential authenticates as a different account:
                // activating it would put the user on the wrong account with
                // every gauge reading normal.
                return Ok("identity-conflict");
            }
            return Ok("ok");
        }
        Ok(match outcome.error.as_deref() {
            Some("invalid_grant" | "no_refresh_token") => "invalid_grant",
            // The live login already holds this slot's grant, so the gate
            // left it to Claude Code: pass over the candidate this tick.
            Some("live-login") => "skip-live-login",
            Some(kind) => match systemic_rank(kind) {
                Some(i) => SYSTEMIC_MESSAGES[i].0,
                None => "transient",
            },
            None => "transient",
        })
    }

    /// Use the token endpoint's free identity to verify or backfill a slot.
    ///
    /// The refresh grant just ran against the slot's own stored credential,
    /// so `token_account` (when the server includes it) names who that
    /// credential really is. True on a *conflict*: a different organization
    /// than the slot records (compared first, whenever both sides record
    /// one), or a different account uuid. An empty slot uuid is backfilled,
    /// but only when no org conflict exists: backfilling a wrong-org
    /// credential's uuid would poison the slot's identity record for good.
    pub(crate) fn note_token_identity(
        &self,
        number: &str,
        token_account: Option<&Identity>,
    ) -> bool {
        let Some(ta) = token_account else {
            return false;
        };
        let ta_uuid = ta.uuid.trim();
        if ta_uuid.is_empty() {
            return false;
        }
        let Ok(slot) = self.switcher.account_identity(number) else {
            return false;
        };
        let slot_org = slot
            .get("organizationUuid")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(ta_org) = ta.organization_uuid.as_deref()
            && !ta_org.is_empty()
            && !slot_org.is_empty()
            && ta_org != slot_org
        {
            return true;
        }
        let slot_uuid = slot.get("uuid").and_then(Value::as_str).unwrap_or("");
        if slot_uuid.is_empty() {
            if let Err(e) = self
                .switcher
                .backfill_account_uuid(number, ta_uuid, None, None)
            {
                // Never let bookkeeping break a freshen.
                log::debug!("uuid backfill failed for account {number}: {e}");
            }
            return false;
        }
        slot_uuid != ta_uuid
    }

    // -- thresholds --------------------------------------------------------------

    /// The account policies, by number.
    pub(crate) fn policies(&self) -> Result<Policies> {
        Ok(self.switcher.account_policies()?.into_iter().collect())
    }

    /// The effective threshold for every account, resolved once per tick
    /// (`policy(n).threshold` if set, else `settings.threshold`) and passed
    /// DOWN, so the two phases of one tick decide on the same lines.
    pub(crate) fn resolve_thresholds(
        &self,
        settings: Option<&AutoSwitchSettings>,
        policies: Option<&Policies>,
    ) -> Result<ThresholdMap> {
        let owned;
        let policies = match policies {
            Some(p) => p,
            None => {
                owned = self.policies()?;
                &owned
            }
        };
        let threshold = match settings {
            Some(s) => s.threshold,
            None => self.settings().threshold,
        };
        Ok(ThresholdMap::new(
            policies
                .iter()
                .filter_map(|(n, p)| p.threshold.map(|t| (n.clone(), t)))
                .collect(),
            threshold,
        ))
    }

    /// The lowest effective threshold across the primary accounts, plus the
    /// active account when it is a fallback one.
    ///
    /// Only for poll cadence, never a switch decision: cadence is fleet-wide,
    /// so it has to be tight enough for whichever account crosses its own
    /// line first. With no overrides this is exactly `settings.threshold`.
    pub(crate) fn min_effective_threshold(&self, thresholds: Option<&ThresholdMap>) -> Result<f64> {
        let owned;
        let thresholds = match thresholds {
            Some(t) => t,
            None => {
                owned = self.resolve_thresholds(None, None)?;
                &owned
            }
        };
        let mut nums = self.switcher.primary_switchable_account_numbers()?;
        if let Some(current) = self.switcher.current_account_number()?
            && !nums.contains(&current)
            && self
                .switcher
                .switchable_account_numbers()?
                .contains(&current)
        {
            nums.push(current);
        }
        Ok(nums
            .iter()
            .map(|n| thresholds.get(n))
            .reduce(f64::min)
            .unwrap_or_else(|| self.settings().threshold))
    }

    /// Pin poll cadence to this tick's threshold map (or a fresh resolve).
    ///
    /// A persisted policy write (`cswap threshold 1 50`) happens in another
    /// process; the engine re-reads it for its decision every tick, so its
    /// cadence must follow too, or a stale 90 against a live 50 goes urgent
    /// at 75% instead of 35%.
    fn pin_poll_inputs(&self, thresholds: Option<&ThresholdMap>) {
        let settings = self.settings();
        let min = self
            .min_effective_threshold(thresholds)
            .unwrap_or(settings.threshold);
        self.switcher
            .set_poll_policy_inputs(min, settings.weekly_threshold, self.models.clone());
    }

    // -- health counters ---------------------------------------------------------

    /// Seed the unreadable-active counters from the state file, so a fresh
    /// engine per tick (`auto --once`) keeps counting toward failover. Counters
    /// left by another account, or by a tick longer ago than twice the
    /// idle-hold cap, are dropped.
    fn load_health_counters(&self, rt: &mut Runtime, state: &State, current: &str) {
        let at = state.get("healthTickAt").and_then(Value::as_f64);
        let fresh = state.get("healthAccount").and_then(Value::as_str) == Some(current)
            && at.is_some_and(|at| {
                let age = self.now() - at;
                (0.0..=2.0 * IDLE_HOLD_MAX_S).contains(&age)
            });
        rt.unhealthy_ticks = match state.get("unhealthyTicks") {
            Some(Value::Number(n)) if fresh && n.is_i64() => {
                n.as_i64().filter(|t| *t > 0).unwrap_or(0)
            }
            _ => 0,
        };
        rt.idle_hold_since = if fresh {
            state.get("idleHoldSince").and_then(Value::as_f64)
        } else {
            None
        };
    }

    fn persist_health_counters(&self, rt: &Runtime) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        let (ticks, since) = (rt.unhealthy_ticks, rt.idle_hold_since);
        let counting = ticks != 0 || since.is_some();
        if !counting && !self.read_state().contains_key("healthAccount") {
            return Ok(());
        }
        let now = self.now();
        let current = rt.health_account.clone();
        self.mutate_state(|state| match (&current, counting) {
            (Some(current), true) => {
                state.insert("unhealthyTicks".into(), json!(ticks));
                state.insert("idleHoldSince".into(), json!(since));
                state.insert("healthAccount".into(), json!(current));
                state.insert("healthTickAt".into(), json!(now));
            }
            _ => {
                for key in [
                    "unhealthyTicks",
                    "idleHoldSince",
                    "healthAccount",
                    "healthTickAt",
                ] {
                    state.shift_remove(key);
                }
            }
        })?;
        Ok(())
    }

    // -- fallback accounts --------------------------------------------------------

    /// Switchable fallback accounts other than `current`, not quarantined, in
    /// rotation order.
    pub(crate) fn fallback_pool(
        &self,
        current: &str,
        quarantined: &BTreeSet<String>,
    ) -> Result<Vec<String>> {
        let primary = self.switcher.primary_switchable_account_numbers()?;
        Ok(self
            .switcher
            .switchable_account_numbers()?
            .into_iter()
            .filter(|n| !primary.contains(n) && n != current && !quarantined.contains(n))
            .collect())
    }

    // -- tick ----------------------------------------------------------------------

    /// Evaluate once: poll usage, maybe switch. Never fails outward.
    pub fn tick(&self) -> TickOutcome {
        let mut rt = self.runtime();
        let outcome = self
            .tick_inner(&mut rt)
            .and_then(|outcome| self.persist_health_counters(&rt).map(|()| outcome));
        match outcome {
            Ok(outcome) => outcome,
            Err(e) => {
                self.emit(EventKind::Error {
                    message: error_message(&e),
                    transient: true,
                });
                TickOutcome::Error
            }
        }
    }

    fn tick_inner(&self, rt: &mut Runtime) -> Result<TickOutcome> {
        rt.sleep_until_ts = None;
        rt.blocked_wait_long = false;
        rt.idle_hold_slow = false;
        let settings = self.settings();
        let priority_mode = settings.strategy == "priority-consume-first";
        let mut state = self.read_state();
        if !self.dry_run {
            // Dry-run writes nothing, so recovered quarantines are only
            // released on real ticks.
            state = self.release_recovered_quarantines(state)?;
        }
        let quarantined: BTreeSet<String> = match state.get("quarantine") {
            Some(Value::Object(q)) => q.keys().cloned().collect(),
            _ => BTreeSet::new(),
        };

        let current = self.switcher.current_account_number()?;
        // A tick with no managed active account keeps the current context; a
        // different account reseeds from the state file.
        if let Some(c) = &current
            && rt.health_account.as_ref() != Some(c)
        {
            self.load_health_counters(rt, &state, c);
            rt.health_account = Some(c.clone());
        }
        let Some(current) = current else {
            self.emit(EventKind::Poll {
                active: None,
                headroom: BTreeMap::new(),
                threshold: settings.threshold,
                fetch_errors: BTreeMap::new(),
                windows: BTreeMap::new(),
                weekly_threshold: settings.weekly_threshold,
            });
            if self.switcher.has_live_login() {
                // Live login exists but cswap doesn't manage it: never act, a
                // switch would overwrite it without a backup.
                self.no_switch(
                    "unmanaged-active-account",
                    "run 'cswap --add-account' to include it in rotation",
                );
            } else {
                self.no_switch(
                    "no-active-account",
                    "log in and run 'cswap --add-account' first",
                );
            }
            return Ok(TickOutcome::NoAction);
        };
        let current = current.as_str();
        let active_ref = account_ref(current, &self.switcher.account_email(current)?);

        // One resolution per tick, threaded down from here on.
        let policies = self.policies()?;
        let thresholds = self.resolve_thresholds(Some(&settings), Some(&policies))?;
        self.pin_poll_inputs(Some(&thresholds));
        let Collected {
            entries,
            usage,
            headroom,
        } = self.collect_scheduled_usage(
            rt,
            current,
            &quarantined,
            Some(thresholds.get(current)),
            settings.weekly_threshold,
        )?;
        self.emit(EventKind::Poll {
            active: Some(active_ref),
            headroom: headroom.clone(),
            // The active account's own line: the number the CLI renders as
            // "the threshold" is the one the departure gate below uses.
            threshold: thresholds.get(current),
            fetch_errors: entries
                .iter()
                .filter(|(n, _)| matches!(usage.get(*n), None | Some(Reading::Unknown)))
                .filter_map(|(n, e)| {
                    let err = e.last_error.as_ref().filter(|err| !err.is_empty())?;
                    Some((n.clone(), err.clone()))
                })
                .collect(),
            windows: usage
                .iter()
                .filter_map(|(n, v)| {
                    let pcts: Vec<(String, f64)> = oauth::relevant_windows(v.dict(), &self.models)
                        .into_iter()
                        .map(|w| (w.label, w.pct))
                        .collect();
                    (!pcts.is_empty()).then(|| (n.clone(), pcts))
                })
                .collect(),
            weekly_threshold: settings.weekly_threshold,
        });

        if !rt.model_check_done {
            self.check_model_names(rt, &quarantined, &usage)?;
        }

        if self.switcher.account_kind_for(current)? == "api_key"
            && !settings.include_api_key_accounts
        {
            self.no_switch("active-api-key", "API-key accounts have no quota to watch");
            return Ok(TickOutcome::NoAction);
        }

        let switchable = self.switcher.switchable_account_numbers()?;
        let primary = self.switcher.primary_switchable_account_numbers()?;
        let active_is_fallback = self.switcher.is_account_fallback(current)?;

        let mut snap = Snap {
            active_headroom: headroom.get(current).copied().flatten(),
            entries,
            usage,
            headroom,
            now: self.now(),
        };
        let active_headroom = snap.active_headroom;
        let mut active_binding: Option<BindingWindow> = None;
        let mut below = false;
        if let Some(ah) = active_headroom {
            // Each window against its OWN line; the closest one decides.
            active_binding = self.binding(
                dict(&snap.usage, current),
                &settings,
                thresholds.get(current),
            );
            below = match &active_binding {
                Some(b) => !b.over(),
                None => (100.0 - ah) < thresholds.get(current),
            };
        }
        let active_entry = snap.entries.get(current).cloned();
        let trigger: &'static str;
        if (active_headroom.is_none() || below)
            && active_reading_blind(active_entry.as_ref(), self.now())
        {
            // A reading at or over its line never comes here: a crossing the
            // store still trusts is acted on below, at once.
            rt.idle_hold_since = None;
            rt.unhealthy_ticks += 1;
            if rt.unhealthy_ticks < settings.unhealthy_ticks {
                self.no_switch(
                    "active-usage-stale",
                    format!(
                        "{}; {}/{} before moving to an account with a recent reading",
                        blind_detail(active_binding.as_ref(), active_entry.as_ref()),
                        rt.unhealthy_ticks,
                        settings.unhealthy_ticks
                    ),
                );
                return Ok(TickOutcome::NoAction);
            }
            trigger = "active-stale";
        } else if let Some(ah) = active_headroom {
            rt.unhealthy_ticks = 0;
            rt.idle_hold_since = None;
            if below {
                if active_is_fallback {
                    // Leave a fallback account as soon as a primary lands.
                    trigger = "fallback-return";
                } else if settings.strategy != "consume-first" && !priority_mode {
                    self.no_switch(
                        "below-threshold",
                        below_line_detail(active_binding.as_ref(), ah, thresholds.get(current)),
                    );
                    return Ok(TickOutcome::NoAction);
                } else {
                    // consume-first: below the threshold we still move to the
                    // account whose weekly window resets soonest, to burn the
                    // most perishable quota first.
                    trigger = if priority_mode {
                        "priority"
                    } else {
                        "consume-first"
                    };
                }
            } else {
                // Exhaustion is physical: at-limit reads the raw headroom.
                trigger = if ah <= 0.0 { "at-limit" } else { "proactive" };
            }
        } else {
            if matches!(snap.usage.get(current), Some(Reading::Sentinel(s)) if s == USAGE_TOKEN_EXPIRED)
            {
                // Expired and the refresh could not complete this pass (lock
                // contention, unattributable lineage, failed persist, or the
                // row's failure backoff). No quota burn, nothing to switch
                // for yet: crawl instead of burning failover ticks.
                let now = self.now();
                let since = *rt.idle_hold_since.get_or_insert(now);
                if now - since <= IDLE_HOLD_MAX_S {
                    rt.unhealthy_ticks = 0;
                    rt.idle_hold_slow = true;
                    self.no_switch(
                        "active-idle",
                        "token expired while Claude Code is idle; resumes on next use",
                    );
                    return Ok(TickOutcome::NoAction);
                }
                // Held far longer than any idle nap should need: likely a
                // dead refresh token with an *active* user.
                log::warn!(
                    "Active token expired and owned for over {:.0} minutes; resuming unhealthy \
                     counting (dead refresh token?)",
                    IDLE_HOLD_MAX_S / 60.0
                );
            } else {
                rt.idle_hold_since = None;
            }
            rt.unhealthy_ticks += 1;
            if rt.unhealthy_ticks < settings.unhealthy_ticks {
                self.no_switch(
                    "active-usage-unknown",
                    format!(
                        "{}/{} before failover",
                        rt.unhealthy_ticks, settings.unhealthy_ticks
                    ),
                );
                return Ok(TickOutcome::NoAction);
            }
            trigger = "failover";
        }

        if COOLDOWN_TRIGGERS.contains(&trigger) && self.in_cooldown(&state) {
            self.no_switch("cooldown", "");
            return Ok(TickOutcome::NoAction);
        }

        // -- candidate selection ------------------------------------------------
        let is_api_key =
            |n: &str| -> Result<bool> { Ok(self.switcher.account_kind_for(n)? == "api_key") };
        let candidates: Vec<String> = primary
            .iter()
            .filter(|n| *n != current && !quarantined.contains(*n))
            .cloned()
            .collect();
        let fallbacks: Vec<String> = switchable
            .iter()
            .filter(|n| !primary.contains(n) && *n != current && !quarantined.contains(*n))
            .cloned()
            .collect();
        let mut oauth_candidates = Vec::new();
        let mut api_key_candidates = Vec::new();
        for n in &candidates {
            if is_api_key(n)? {
                api_key_candidates.push(n.clone());
            } else {
                oauth_candidates.push(n.clone());
            }
        }
        let mut fallback_oauth = Vec::new();
        for n in &fallbacks {
            if is_api_key(n)? {
                api_key_candidates.push(n.clone());
            } else {
                fallback_oauth.push(n.clone());
            }
        }
        if !settings.include_api_key_accounts {
            api_key_candidates.clear();
        }
        if trigger == "active-stale" && oauth_candidates.is_empty() && fallback_oauth.is_empty() {
            // No OAuth peer to measure: staying, as "nothing to do". An
            // API-key account is the last resort for an account that must be
            // left, which this is not.
            return Ok(self.stay_blind(active_binding.as_ref(), active_entry.as_ref()));
        }
        if trigger == "fallback-return" && oauth_candidates.is_empty() {
            return Ok(self.stay_on_fallback());
        }
        if matches!(trigger, "consume-first" | "priority")
            && oauth_candidates.is_empty()
            && let Some(ah) = active_headroom
        {
            // A healthy below-threshold account with no OAuth peer: the same
            // state `best` reports as below-threshold. API-key and fallback
            // accounts don't change that: a nudge never targets them.
            self.no_switch(
                "below-threshold",
                below_line_detail(active_binding.as_ref(), ah, thresholds.get(current)),
            );
            return Ok(TickOutcome::NoAction);
        }
        if oauth_candidates.is_empty() && api_key_candidates.is_empty() && fallback_oauth.is_empty()
        {
            // Won't change until the user adds or recovers an account.
            rt.blocked_wait_long = true;
            self.no_switch("no-candidates", "");
            return Ok(TickOutcome::Blocked);
        }

        let ctx = TickCtx {
            trigger,
            settings: &settings,
            thresholds: &thresholds,
            policies: &policies,
            current,
            state: &state,
            priority_mode,
            consume_first: settings.strategy == "consume-first",
            active_enabled: primary.iter().any(|n| n == current),
        };

        if trigger == "active-stale" {
            // The landing must be measured in this pass; asked for only now,
            // once the count and the cooldown allow a move. The active row is
            // left to its own backoff.
            let fetch: BTreeSet<String> = oauth_candidates.iter().cloned().collect();
            snap = Snap::new(
                self.entries(Some(&fetch), false)?,
                &self.models,
                current,
                self.now(),
            );
            if !active_reading_blind(snap.entries.get(current), self.now()) {
                // Another surface read the active account while this tick
                // ran: the reason to leave is gone.
                rt.unhealthy_ticks = 0;
                self.no_switch("active-usage-refreshed", "read again during this check");
                return Ok(TickOutcome::NoAction);
            }
        }

        if trigger == "fallback-return" {
            return self.fallback_return(rt, &ctx, snap, &oauth_candidates, &candidates);
        }

        let (mut ordered, mut any_known, mut active_reset_ts) =
            self.rank(&ctx, &oauth_candidates, &snap);

        if trigger != "active-stale"
            && (trigger == "consume-first" || priority_mode)
            && !ordered.is_empty()
        {
            // Two-phase commit: the provisional pick may have ridden a
            // snapshot up to CANDIDATE_MAX_INTERVAL_S stale (consume-first
            // decides below the escalation band). A switch is imminent, so
            // spend the fetches now and re-decide on fresh data. The trigger
            // is deliberately not re-classified.
            let mut fetch: BTreeSet<String> = candidates.iter().cloned().collect();
            fetch.insert(current.to_owned());
            snap = Snap::new(
                self.entries(Some(&fetch), false)?,
                &self.models,
                current,
                self.now(),
            );
            (ordered, any_known, active_reset_ts) = self.rank(&ctx, &oauth_candidates, &snap);
        }

        let priority_active_ready = priority_mode
            && ctx.active_enabled
            && self.priority_ready(
                dict(&snap.usage, current),
                snap.headroom.get(current).copied().flatten(),
                &settings,
                thresholds.get(current),
            );
        let forced = matches!(
            trigger,
            "at-limit" | "failover" | "proactive" | "active-stale"
        ) || (priority_mode && !priority_active_ready);
        let mut considered = oauth_candidates.clone();
        let mut admitted = false;
        if ordered.is_empty() && forced && !fallback_oauth.is_empty() {
            // Admit the fallback accounts, last: fetched in this tick, since
            // they are not escalated with the primaries.
            snap = self.fetch_fallbacks(&fallback_oauth, current)?;
            let (fb, fb_known, _) = self.rank(&ctx, &fallback_oauth, &snap);
            ordered = fb;
            any_known = any_known || fb_known;
            considered.extend(fallback_oauth.iter().cloned());
            admitted = true;
        }

        if trigger == "active-stale" && ordered.is_empty() {
            return Ok(self.stay_blind(active_binding.as_ref(), active_entry.as_ref()));
        }

        if ordered.is_empty()
            && !api_key_candidates.is_empty()
            && !matches!(trigger, "consume-first" | "priority")
            && !priority_active_ready
        {
            // Last resort when we must move: metered API-key accounts
            // (unmeasurable headroom). Never for a below-threshold nudge.
            ordered = api_key_candidates.clone();
        }

        if ordered.is_empty() {
            return Ok(self.report_nothing_qualified(
                rt,
                &ctx,
                &snap,
                &considered,
                any_known,
                active_reset_ts,
                priority_active_ready,
            ));
        }

        // -- freshen + switch ---------------------------------------------------
        let pool: Vec<String> = oauth_candidates
            .iter()
            .chain(&fallback_oauth)
            .cloned()
            .collect();
        match self.try_targets(&ctx, &snap, &ordered, &pool, priority_active_ready)? {
            Attempt::Done(outcome) => Ok(outcome),
            Attempt::Fell {
                systemic,
                transient,
            } => {
                if systemic.is_none()
                    && !transient
                    && forced
                    && !admitted
                    && !fallback_oauth.is_empty()
                {
                    // Every primary target failed freshening: the fallback
                    // accounts are next.
                    let snap = self.fetch_fallbacks(&fallback_oauth, current)?;
                    let (fb, _, _) = self.rank(&ctx, &fallback_oauth, &snap);
                    if !fb.is_empty() {
                        match self.try_targets(&ctx, &snap, &fb, &pool, priority_active_ready)? {
                            Attempt::Done(outcome) => return Ok(outcome),
                            Attempt::Fell {
                                systemic,
                                transient,
                            } => {
                                return Ok(self.report_fell(systemic, transient));
                            }
                        }
                    }
                }
                Ok(self.report_fell(systemic, transient))
            }
        }
    }

    /// Refetch the fallback accounts and re-read the snapshot.
    fn fetch_fallbacks(&self, fallback_oauth: &[String], current: &str) -> Result<Snap> {
        let fetch: BTreeSet<String> = fallback_oauth.iter().cloned().collect();
        Ok(Snap::new(
            self.entries(Some(&fetch), false)?,
            &self.models,
            current,
            self.now(),
        ))
    }

    /// Rank `cands` for the tick's trigger, with the no-return bar.
    ///
    /// The bar is applied, and lifted only when that empties the ranking AND
    /// the barred account is a different proposition from the one we left
    /// ([`AutoSwitchEngine::left_account_recovered`]). Emptiness alone cannot
    /// be the release: on two accounts barring the one candidate ALWAYS
    /// empties the list (measured: `n=2 barred-rank EMPTY=320 NONEMPTY=0`),
    /// so an emptiness-only release fires every tick and the bar is inert at
    /// the fleet size the flap was reported on.
    fn rank(
        &self,
        ctx: &TickCtx<'_>,
        cands: &[String],
        snap: &Snap,
    ) -> (Vec<String>, bool, Option<f64>) {
        if ctx.trigger == "active-stale" {
            // Its own landing rule, and no no-return bar: the account this
            // engine left qualifies again only once it has been read anew.
            let ordered = self.rank_verified_landings(&LandingArgs {
                oauth_candidates: cands,
                entries: &snap.entries,
                usage: &snap.usage,
                headroom: &snap.headroom,
                settings: ctx.settings,
                now: snap.now,
                thresholds: ctx.thresholds,
                policies: ctx.policies,
                verified: true,
                margin: ctx.settings.hysteresis_pct,
            });
            return (ordered, true, None);
        }
        if ctx.priority_mode {
            // Strict landing and a stable priority/reset ordering make the
            // escape and no-return heuristics unnecessary: a recovered higher
            // tier reclaims work right after the cooldown.
            return self.rank_priority_candidates(&PriorityArgs {
                oauth_candidates: cands,
                usage: &snap.usage,
                headroom: &snap.headroom,
                current: ctx.current,
                active_enabled: ctx.active_enabled,
                settings: ctx.settings,
                now: snap.now,
                thresholds: ctx.thresholds,
                policies: ctx.policies,
            });
        }
        // Recomputed per snapshot: the two-phase commit replaces the
        // headroom the release reads.
        let recovered = self.left_account_recovered(
            ctx.state,
            &snap.usage,
            &snap.headroom,
            snap.active_headroom,
            ctx.settings,
            snap.now,
            Some(ctx.current),
            Some(ctx.thresholds),
            Some(&snap.entries),
        );
        let no_return = self.no_return_account(
            ctx.trigger,
            ctx.state,
            &snap.headroom,
            snap.active_headroom,
            recovered,
            ctx.settings,
            Some(ctx.current),
            &snap.usage,
            Some(ctx.thresholds),
        );
        let barred = RankArgs {
            trigger: ctx.trigger,
            consume_first: ctx.consume_first,
            oauth_candidates: cands,
            no_return: no_return.as_deref(),
            usage: &snap.usage,
            headroom: &snap.headroom,
            current: ctx.current,
            active_headroom: snap.active_headroom,
            settings: ctx.settings,
            now: snap.now,
            thresholds: Some(ctx.thresholds),
        };
        let ranked = self.rank_candidates(&barred);
        if no_return.is_some() && ranked.0.is_empty() && recovered {
            let unbarred = self.rank_candidates(&RankArgs {
                no_return: None,
                ..barred
            });
            if !unbarred.0.is_empty() {
                return unbarred;
            }
        }
        ranked
    }

    /// The active account is a fallback one, below its own lines: return to
    /// a primary that lands with room, ranked on the stored snapshot and,
    /// when one qualifies, again on a fresh read before switching.
    fn fallback_return(
        &self,
        _rt: &mut Runtime,
        ctx: &TickCtx<'_>,
        snap: Snap,
        oauth_candidates: &[String],
        candidates: &[String],
    ) -> Result<TickOutcome> {
        let landings = |snap: &Snap, verified: bool| {
            self.rank_verified_landings(&LandingArgs {
                oauth_candidates,
                entries: &snap.entries,
                usage: &snap.usage,
                headroom: &snap.headroom,
                settings: ctx.settings,
                now: snap.now,
                thresholds: ctx.thresholds,
                policies: ctx.policies,
                verified,
                margin: ctx.settings.fallback_return_margin(),
            })
        };
        let mut snap = snap;
        let mut ordered = landings(&snap, false);
        if !ordered.is_empty() {
            let mut fetch: BTreeSet<String> = candidates.iter().cloned().collect();
            fetch.insert(ctx.current.to_owned());
            snap = Snap::new(
                self.entries(Some(&fetch), false)?,
                &self.models,
                ctx.current,
                self.now(),
            );
            ordered = landings(&snap, true);
        }
        if ordered.is_empty() {
            return Ok(self.stay_on_fallback());
        }
        match self.try_targets(ctx, &snap, &ordered, oauth_candidates, false)? {
            Attempt::Done(outcome) => Ok(outcome),
            Attempt::Fell {
                systemic: None,
                transient: false,
            } => Ok(self.stay_on_fallback()),
            Attempt::Fell {
                systemic,
                transient,
            } => Ok(self.report_fell(systemic, transient)),
        }
    }

    fn stay_on_fallback(&self) -> TickOutcome {
        self.no_switch(
            "staying-on-fallback",
            "no primary account is below its switch lines with room to spare",
        );
        TickOutcome::NoAction
    }

    /// Nothing qualified: say why, and how long to wait.
    #[allow(clippy::too_many_arguments)]
    fn report_nothing_qualified(
        &self,
        rt: &mut Runtime,
        ctx: &TickCtx<'_>,
        snap: &Snap,
        considered: &[String],
        any_known: bool,
        active_reset_ts: Option<f64>,
        priority_active_ready: bool,
    ) -> TickOutcome {
        if priority_active_ready {
            self.no_switch(
                "already-consuming-priority",
                "no usable account has higher priority or an earlier weekly reset in this tier",
            );
            return TickOutcome::NoAction;
        }
        if ctx.priority_mode {
            self.no_switch(
                "no-qualifying-candidate",
                "no candidate is below every switch line with readable usage; waiting for recovery",
            );
            return TickOutcome::Blocked;
        }
        if !any_known {
            // No candidate readable this tick, for every strategy.
            self.no_switch("no-comparison", "no candidate has readable usage");
            return TickOutcome::Blocked;
        }
        if ctx.trigger == "consume-first" {
            // Below the threshold and healthy: staying is correct, never a
            // block. Say why nothing qualified.
            if active_reset_ts.is_none() {
                self.no_switch(
                    "reset-unknown",
                    "active account's weekly reset time is unknown; consume-first is idle until \
                     it is reported",
                );
                return TickOutcome::NoAction;
            }
            self.no_switch(
                "already-consuming-soonest",
                "no sooner-resetting account with room to spare",
            );
            return TickOutcome::NoAction;
        }
        // "All exhausted" (and its reset-aware sleep) only when literally
        // true: every candidate's usage is known and at its limit. One that
        // merely failed the hysteresis gate, or is unreadable this tick, can
        // become viable at any moment, so those keep the normal cadence.
        let truly_exhausted = considered.iter().all(|n| {
            snap.headroom
                .get(n)
                .copied()
                .flatten()
                .is_some_and(|h| h <= 0.0)
        });
        if !truly_exhausted {
            self.no_switch(
                "no-qualifying-candidate",
                "no candidate is below its switch lines and better than the active account by \
                 the hysteresis margin, or usage is unreadable this tick",
            );
            return TickOutcome::Blocked;
        }
        rt.blocked_wait_long = true;
        let earliest = self.earliest_recovery(&snap.usage);
        if let Some(ts) = earliest {
            rt.sleep_until_ts = Some(ts + RESET_SLACK_S);
        }
        self.emit(EventKind::AllExhausted {
            earliest_reset_at: earliest.map(iso_utc),
        });
        TickOutcome::Blocked
    }

    fn report_fell(&self, systemic: Option<&'static str>, transient: bool) -> TickOutcome {
        if let Some(kind) = systemic {
            let message = SYSTEMIC_MESSAGES
                .iter()
                .find(|(s, _)| *s == kind)
                .map_or("", |(_, m)| m);
            self.emit(EventKind::Error {
                message: format!("could not freshen: {message}"),
                transient: true,
            });
            return TickOutcome::Error;
        }
        if transient {
            self.emit(EventKind::Error {
                message: "could not freshen any candidate (network?)".into(),
                transient: true,
            });
            return TickOutcome::Error;
        }
        self.no_switch("no-viable-target", "");
        TickOutcome::Blocked
    }

    /// Freshen and switch to the first viable target of `ordered`.
    fn try_targets(
        &self,
        ctx: &TickCtx<'_>,
        snap: &Snap,
        ordered: &[String],
        pool: &[String],
        priority_active_ready: bool,
    ) -> Result<Attempt> {
        // The departure snapshot of the account we are leaving, taken from
        // the SAME snapshot the ranking just decided on.
        let left = (
            snap.active_headroom,
            binding_recovery_ts(
                dict(&snap.usage, ctx.current),
                &self.models,
                snap.now,
                Some(ctx.thresholds.get(ctx.current)),
                ctx.settings.weekly_threshold,
                Some(ctx.settings.threshold),
            ),
        );
        let mut transient = false;
        let mut systemic: Option<&'static str> = None;
        for num in ordered {
            let email = self.switcher.account_email(num)?;
            if ctx.trigger == "consume-first" || (ctx.priority_mode && pool.contains(num)) {
                // The refetch is best-effort: the collector refuses accounts
                // in backoff or claimed by a concurrent poller, which then
                // serve stored entries. Consume-first is opportunistic: never
                // act on stale data or slide to a worse-ranked target. An
                // unusable active under priority must not be stranded by one
                // stale candidate when a lower-ranked fresh one can take over.
                let fresh = snap.entries.get(num).is_some_and(|e| e.fresh(self.now()));
                if !fresh {
                    self.no_switch(
                        "stale-usage",
                        format!(
                            "account {num} usage could not be refreshed this tick (backoff or a \
                             concurrent poller); retrying"
                        ),
                    );
                    if ctx.priority_mode && !priority_active_ready {
                        continue;
                    }
                    return Ok(Attempt::Done(TickOutcome::NoAction));
                }
            }
            if self.dry_run {
                // Dry-run stops at the decision: freshening is a mutation.
                return Ok(Attempt::Done(self.perform(
                    num,
                    &email,
                    ctx.trigger,
                    left,
                    None,
                )?));
            }
            match self.freshen_target(num, &email)? {
                // Alive but another account's credential: quarantine
                // (released once a re-add replaces it).
                "identity-conflict" => self.quarantine(num, &email, "identity-conflict")?,
                "invalid_grant" => self.quarantine(num, &email, "invalid_grant")?,
                "transient" => transient = true,
                "skip-live-session" | "skip-live-login" => {}
                "ok" => {
                    let detail = self.fallback_entry_detail(ctx, snap, num)?;
                    return Ok(Attempt::Done(self.perform(
                        num,
                        &email,
                        ctx.trigger,
                        left,
                        detail,
                    )?));
                }
                status => {
                    // ONE cause is reported, so it must be the one worth
                    // acting on: the most actionable, never simply the last.
                    if let Some(rank) = systemic_rank(status)
                        && systemic.is_none_or(|s| systemic_rank(s).is_some_and(|r| rank < r))
                    {
                        systemic = Some(SYSTEMIC_MESSAGES[rank].0);
                    }
                }
            }
        }
        Ok(Attempt::Fell {
            systemic,
            transient,
        })
    }

    /// Keep a blind active account for want of a measured landing. Staying
    /// is the decision, not a block: nothing measured is better.
    fn stay_blind(
        &self,
        binding: Option<&BindingWindow>,
        entry: Option<&UsageEntry>,
    ) -> TickOutcome {
        self.no_switch(
            "no-verified-target",
            format!(
                "{}; staying: no other account has a recent reading with room to spare",
                blind_detail(binding, entry)
            ),
        );
        TickOutcome::NoAction
    }

    /// Why a move onto a fallback account from a primary was forced, for
    /// the switch history: each primary's binding window against its own
    /// line ("#1 5h 96% (line 90%), #2 usage unknown"). `None` for any other
    /// move.
    fn fallback_entry_detail(
        &self,
        ctx: &TickCtx<'_>,
        snap: &Snap,
        target: &str,
    ) -> Result<Option<String>> {
        if !self.switcher.is_account_fallback(target)?
            || self.switcher.is_account_fallback(ctx.current)?
        {
            return Ok(None);
        }
        let parts: Vec<String> = self
            .switcher
            .primary_switchable_account_numbers()?
            .iter()
            .map(|n| {
                match self.binding(dict(&snap.usage, n), ctx.settings, ctx.thresholds.get(n)) {
                    Some(b) => format!(
                        "#{n} {} {}% (line {}%)",
                        b.label,
                        pct_label(b.pct),
                        pct_label(b.line)
                    ),
                    None => format!("#{n} usage unknown"),
                }
            })
            .collect();
        Ok((!parts.is_empty()).then(|| parts.join(", ")))
    }

    fn perform(
        &self,
        number: &str,
        email: &str,
        trigger: &str,
        left: (Option<f64>, f64),
        detail: Option<String>,
    ) -> Result<TickOutcome> {
        if self.dry_run {
            let current = self.switcher.current_account_number()?;
            let from = match &current {
                Some(c) => Some(account_ref(c, &self.switcher.account_email(c)?)),
                None => None,
            };
            self.emit(EventKind::Switch {
                trigger: trigger.into(),
                from,
                to: Some(account_ref(number, email)),
                warnings: Vec::new(),
                dry_run: true,
            });
            return Ok(TickOutcome::Switched);
        }

        // Hold the state lock across recheck -> switch -> record, so two
        // concurrent engines (loop + cron --once) make one serialized
        // decision: the loser re-reads the winner's lastSwitchAt and backs
        // off. No deadlock cycle: the switch path never takes this lock.
        let result = {
            let _lock = self.state_lock()?;
            let mut state = self.read_state();
            if COOLDOWN_TRIGGERS.contains(&trigger) && self.in_cooldown(&state) {
                self.no_switch("cooldown", "");
                return Ok(TickOutcome::NoAction);
            }
            let result = self.switch_to(number, trigger, detail)?;
            let switched = result
                .as_ref()
                .and_then(|r| r.get("switched"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Some(result) = result.clone().filter(|_| switched) else {
                self.no_switch(
                    "already-active",
                    result
                        .as_ref()
                        .and_then(|r| r.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                );
                return Ok(TickOutcome::NoAction);
            };
            state.insert("schemaVersion".into(), json!(STATE_SCHEMA_VERSION));
            state.insert("lastSwitchAt".into(), json!(self.now()));
            state.insert("lastSwitchTo".into(), json!(number));
            // WHERE we came from, so the next tick can refuse to undo this,
            // and WHAT IT LOOKED LIKE, so that refusal has a release burn
            // cannot fake. `inf` is stored as null.
            state.insert(
                "lastSwitchFrom".into(),
                result
                    .get("from")
                    .and_then(|f| f.get("number"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            state.insert("leftHeadroom".into(), json!(left.0));
            state.insert(
                "leftRecoveryAt".into(),
                if left.1.is_infinite() {
                    Value::Null
                } else {
                    json!(left.1)
                },
            );
            // The departure's own trigger, so the release never infers it
            // from the snapshot's shape.
            state.insert("leftTrigger".into(), json!(trigger));
            atomic_write_json(&self.switcher.env, &self.state_path, &state)?;
            result
        };

        self.emit(EventKind::Switch {
            trigger: trigger.into(),
            from: result.get("from").cloned().filter(|v| !v.is_null()),
            to: result.get("to").cloned().filter(|v| !v.is_null()),
            warnings: result
                .get("warnings")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            dry_run: false,
        });
        Ok(TickOutcome::Switched)
    }

    /// Switch, with the trigger (and the fallback-entry detail) the switch
    /// history records.
    fn switch_to(
        &self,
        number: &str,
        trigger: &str,
        detail: Option<String>,
    ) -> Result<Option<Value>> {
        #[cfg(test)]
        if let Some(f) = self.hooks.switch() {
            return f(self, number);
        }
        self.switcher.with_switch_reason(trigger, detail, || {
            self.switcher.switch_to(number, true, false)
        })
    }

    // -- helpers ------------------------------------------------------------------

    pub(crate) fn in_cooldown(&self, state: &State) -> bool {
        match state.get("lastSwitchAt").and_then(Value::as_f64) {
            Some(last) => (self.now() - last) < self.settings().cooldown_seconds,
            None => false,
        }
    }

    /// One-shot `autoswitch.model` typo guard.
    ///
    /// A configured name no account reports means the filter looks active
    /// while gating nothing. That is only provable once every relevant OAuth
    /// account has readable usage this tick (adaptive polling legitimately
    /// leaves gaps before that), and never worth a forced refresh of its own.
    fn check_model_names(
        &self,
        rt: &mut Runtime,
        quarantined: &BTreeSet<String>,
        usage: &Usage,
    ) -> Result<()> {
        let mut wanted: Vec<(String, String)> = Vec::new();
        for m in &self.models {
            let low = m.to_lowercase();
            if low != "all" {
                match wanted.iter_mut().find(|(l, _)| *l == low) {
                    Some(slot) => slot.1 = m.clone(),
                    None => wanted.push((low, m.clone())),
                }
            }
        }
        if wanted.is_empty() {
            rt.model_check_done = true; // bare "all" needs no name match
            return Ok(());
        }
        let mut values = Vec::new();
        for n in self.switcher.switchable_account_numbers()? {
            if quarantined.contains(&n) || self.switcher.account_kind_for(&n)? == "api_key" {
                continue;
            }
            values.push(dict(usage, &n));
        }
        if values.is_empty() || values.iter().any(Option::is_none) {
            return Ok(()); // not every account observed yet
        }
        let seen: BTreeSet<String> = values
            .iter()
            .flatten()
            .filter_map(|v| v.get("scoped").and_then(Value::as_array))
            .flatten()
            .filter_map(|s| s.get("name").and_then(Value::as_str).map(str::to_lowercase))
            .collect();
        rt.model_check_done = true;
        let missing: Vec<&str> = wanted
            .iter()
            .filter(|(low, _)| !seen.contains(low))
            .map(|(_, name)| name.as_str())
            .collect();
        if !missing.is_empty() {
            self.emit(EventKind::ConfigWarning {
                message: format!(
                    "autoswitch.model: {} matches no account's usage windows — only the 5h/7d \
                     limits are being watched for it (typo?)",
                    missing.join(", ")
                ),
            });
        }
        Ok(())
    }

    /// Earliest moment any account becomes usable again (epoch), or `None`
    /// when that moment can't be proven.
    ///
    /// Per account that is the *latest* reset among its at-100% relevant
    /// windows (an account blocked on both 5h and a scoped weekly limit isn't
    /// usable when the 5h rolls over), then the minimum across accounts, the
    /// active one included. A blocked account whose exhausted windows carry
    /// no reset time could recover at any moment, so it makes the answer
    /// unprovable: `None`, and the bounded blocked cadence re-checks.
    pub(crate) fn earliest_recovery(&self, usage: &Usage) -> Option<f64> {
        let now = self.now();
        let mut earliest: Option<f64> = None;
        for value in usage.values() {
            let Some(value) = value.dict() else { continue };
            let blocked = oauth::relevant_windows(Some(value), &self.models)
                .iter()
                .any(|w| w.pct >= 100.0);
            if !blocked {
                continue;
            }
            let usable_at = poll_policy::limiting_reset_ts(Some(value), &self.models)?;
            if usable_at <= now {
                return None;
            }
            if earliest.is_none_or(|e| usable_at < e) {
                earliest = Some(usable_at);
            }
        }
        earliest
    }

    // -- loop ---------------------------------------------------------------------

    /// Ask [`AutoSwitchEngine::run_loop`] to exit; wakes it from any sleep.
    /// Safe before the loop starts: the stop is never cleared, so the loop
    /// exits at once (engines are single-use).
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// Cut the current inter-tick sleep short and tick now.
    pub fn wake(&self) {
        *self.woken.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.wake_cv.notify_all();
    }

    /// Session override from a frontend: retarget the trigger and poll
    /// cadence mid-run. Threshold only; the model axes are fixed at
    /// construction. Each tick snapshots the settings once.
    pub fn apply_threshold(&self, threshold: f64) {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .threshold = threshold;
        // Recomputed, not passed through: a per-account override may still
        // be lower than the new session global.
        self.pin_poll_inputs(None);
    }

    /// Seconds to wait after a tick with this outcome.
    pub fn next_delay(&self, outcome: TickOutcome) -> f64 {
        let interval = self.settings().interval_seconds;
        let rt = self.runtime().clone();
        match outcome {
            TickOutcome::Blocked => {
                if let Some(until) = rt.sleep_until_ts {
                    let delay = until - self.now();
                    return delay.max(interval).min(MAX_SLEEP_S);
                }
                if rt.blocked_wait_long {
                    // Truly exhausted with no reset known, or no candidates.
                    return interval.max(NO_RESET_FALLBACK_S);
                }
                // Blocked on something that can resolve any tick: keep the
                // normal cadence so the at-limit escape isn't missed.
            }
            TickOutcome::NoAction if rt.idle_hold_slow => {
                // Idle-hold: nothing changes until the user comes back.
                return interval.max(NO_RESET_FALLBACK_S);
            }
            _ => {}
        }
        // ±10% jitter so machines don't synchronize their requests.
        self.respect_poll_plan(interval * (0.9 + 0.2 * self.jitter()))
    }

    fn jitter(&self) -> f64 {
        #[cfg(test)]
        if let Some(j) = self.hooks.jitter() {
            return j;
        }
        poll_policy::random_unit()
    }

    /// Shorten a normal-cadence sleep to the store's own next-poll time.
    ///
    /// The planner tightens the active row to `URGENT_INTERVAL_S` while it
    /// burns toward the threshold, but a loop sleeping `interval_seconds`
    /// would run the plan late (measured mid-episode: due 112 s ago with
    /// minutes of sleep left). Only ever shortens, never below the planner's
    /// floor; best-effort.
    fn respect_poll_plan(&self, delay: f64) -> f64 {
        let Ok(Some(current)) = self.switcher.current_account_number() else {
            return delay;
        };
        let Ok(entries) = self.entries(Some(&BTreeSet::new()), false) else {
            return delay;
        };
        let Some(next) = entries.get(&current).and_then(|e| e.next_poll_at) else {
            return delay;
        };
        // Clamp the DEADLINE, not the result, so a delay already below the
        // floor is never raised.
        let due_in = next - self.now();
        delay.min(due_in.max(poll_policy::URGENT_INTERVAL_S))
    }

    /// Tick until [`AutoSwitchEngine::stop`]; a failing tick never ends it.
    pub fn run_loop(&self) -> i32 {
        // Once per loop: a settings key nothing reads would otherwise leave
        // the loop running on a default with no trace of why.
        log_unrecognized_keys(&self.switcher.backup_dir);
        loop {
            // Clear at the top, not after the wait: a wake racing a wait
            // timeout is then never lost.
            *self.woken.lock().unwrap_or_else(|e| e.into_inner()) = false;
            if self.stopped.load(Ordering::SeqCst) {
                return 0;
            }
            let outcome = self.tick();
            let delay = self.next_delay(outcome);
            if delay > self.settings().interval_seconds * 1.5 {
                self.emit(EventKind::Sleep {
                    seconds: delay,
                    until: iso_utc_seconds(self.now() + delay),
                });
            }
            self.wait(delay);
        }
    }

    /// Sleep up to `delay` seconds, or until woken.
    fn wait(&self, delay: f64) {
        #[cfg(test)]
        if let Some(f) = self.hooks.wait() {
            f(self, delay);
            return;
        }
        let guard = self.woken.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.wake_cv.wait_timeout_while(
            guard,
            Duration::from_secs_f64(delay.max(0.0)),
            |woken| !*woken,
        );
    }
}

/// An error as the `error` event states it.
fn error_message(e: &Error) -> String {
    e.to_string()
}
