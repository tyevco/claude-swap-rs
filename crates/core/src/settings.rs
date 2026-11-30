//! Tool settings persisted at `<backup root>/settings.json`. Ports `settings.py`.
//!
//! One versioned JSON file for user-tunable cswap preferences, written
//! atomically with the backup dir's 0600/0700 modes. v1 carries the
//! `autoswitch`, `ui`, `run`, `updates` and `usage` sections; other sections can
//! be added additively. Unknown keys (future fields, other tools' experiments)
//! survive a round trip.
//!
//! `settings.local.json` beside it is opt-in: once someone creates it, it
//! overrides `settings.json` (a section present in both merges key by key,
//! local wins; any other value is replaced) and takes every write, so a
//! version-controlled `settings.json` is left alone. [`settings_write_path`]
//! names the file a write lands in.
//!
//! Reading is forgiving: a missing or corrupt file yields defaults with a
//! logged warning, never a failure, so a bad hand edit degrades to default
//! behaviour. Like Python's `json`, a read accepts `NaN`, `Infinity` and
//! integers of any size (a non-finite number reads as `null`, an integer past
//! `f64` as ±1e308; both then clamp as Python's would, except that a boolean
//! setting reads `NaN` as false where Python reads it as true). The write path
//! (`cswap config set`/`unset`) parses strictly and refuses such a file rather
//! than rewrite it.
//!
//! A key nothing reads (a typo, or a key from another version) is kept in the
//! file but changes nothing. [`unrecognized_keys`] finds those: `cswap config`
//! lists them and the auto-switch loop logs them as it starts.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value};

use crate::fsutil::{self, WriteOptions};
use crate::{Env, Error, Result};

pub const SETTINGS_SCHEMA_VERSION: i64 = 1;
pub const SETTINGS_FILENAME: &str = "settings.json";
pub const LOCAL_SETTINGS_FILENAME: &str = "settings.local.json";
pub const AUTOSWITCH_STRATEGIES: &[&str] = &[
    "best",
    "weekly-first",
    "consume-first",
    "priority-consume-first",
];

/// The sections the loaders read, in registry order.
pub const SECTIONS: &[&str] = &["autoswitch", "ui", "run", "updates", "usage"];

/// Policy knobs for the auto-switch engine (`cswap auto`).
///
/// `threshold` is the switch line for the 5-hour window and, while
/// `weekly_threshold` is unset, for every window: each of an account's usage
/// windows (5h, 7d, and any per-model window named by `model`) is judged
/// against its own line, and the engine looks for a better account once any of
/// them is at or over it. 90 rather than 95 leaves margin for the macOS ~30s
/// Keychain pickup tail and for heavy subagent turns burning past the mark
/// before a swap lands. `weekly_threshold` gives the 7-day window and the
/// per-model windows (they all reset weekly) their own line: the weekly window
/// is the budget, so it is worth running closer to its ceiling than the 5-hour
/// window, which recycles in hours. A proactive candidate must itself sit below
/// each of its lines (never land somewhere that re-triggers next tick) and beat
/// the active account by at least `hysteresis_pct` points of headroom measured
/// against those lines, so two accounts hovering at the line never ping-pong
/// while a strictly better account is always taken. Under the `consume-first`
/// strategy `hysteresis_pct` is instead the room a landing needs: that many
/// points left under each of the target's own lines.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoSwitchSettings {
    pub threshold: f64,
    /// Switch line for the 7-day window and every per-model scoped window.
    /// `None`: `threshold` governs every window.
    pub weekly_threshold: Option<f64>,
    pub interval_seconds: f64,
    pub cooldown_seconds: f64,
    pub hysteresis_pct: f64,
    /// One of [`AUTOSWITCH_STRATEGIES`].
    pub strategy: String,
    pub include_api_key_accounts: bool,
    pub unhealthy_ticks: i64,
    /// Comma-separated model display name(s) (e.g. "Fable" or "Fable,Opus"), or
    /// "all" for every scoped window an account reports. Each named model's
    /// per-model weekly limit is folded into the binding window, so the engine
    /// switches off an account whose model quota is exhausted even while its
    /// 5h/7d windows still have headroom. `None`: account-wide 5h/7d only.
    pub model: Option<String>,
}

impl Default for AutoSwitchSettings {
    fn default() -> Self {
        AutoSwitchSettings {
            threshold: 90.0,
            weekly_threshold: None,
            interval_seconds: 60.0,
            cooldown_seconds: 300.0,
            hysteresis_pct: 10.0,
            strategy: "best".into(),
            include_api_key_accounts: false,
            unhealthy_ticks: 3,
            model: None,
        }
    }
}

impl AutoSwitchSettings {
    fn get(&self, field: &str) -> SettingValue {
        use SettingValue as V;
        match field {
            "threshold" => V::Float(self.threshold),
            "weekly_threshold" => self.weekly_threshold.map_or(V::None, V::Float),
            "interval_seconds" => V::Float(self.interval_seconds),
            "cooldown_seconds" => V::Float(self.cooldown_seconds),
            "hysteresis_pct" => V::Float(self.hysteresis_pct),
            "strategy" => V::Str(self.strategy.clone()),
            "include_api_key_accounts" => V::Bool(self.include_api_key_accounts),
            "unhealthy_ticks" => V::Int(self.unhealthy_ticks),
            "model" => self.model.clone().map_or(V::None, V::Str),
            _ => unreachable!("unknown autoswitch field {field}"),
        }
    }

    fn set(&mut self, field: &str, value: SettingValue) {
        match field {
            "threshold" => self.threshold = value.as_f64().unwrap_or(self.threshold),
            "weekly_threshold" => self.weekly_threshold = value.as_f64(),
            "interval_seconds" => {
                self.interval_seconds = value.as_f64().unwrap_or(self.interval_seconds)
            }
            "cooldown_seconds" => {
                self.cooldown_seconds = value.as_f64().unwrap_or(self.cooldown_seconds)
            }
            "hysteresis_pct" => self.hysteresis_pct = value.as_f64().unwrap_or(self.hysteresis_pct),
            "strategy" => {
                if let SettingValue::Str(s) = value {
                    self.strategy = s;
                }
            }
            "include_api_key_accounts" => {
                if let SettingValue::Bool(b) = value {
                    self.include_api_key_accounts = b;
                }
            }
            "unhealthy_ticks" => {
                if let SettingValue::Int(i) = value {
                    self.unhealthy_ticks = i;
                }
            }
            "model" => {
                self.model = match value {
                    SettingValue::Str(s) => Some(s),
                    _ => None,
                }
            }
            _ => unreachable!("unknown autoswitch field {field}"),
        }
    }
}

/// Appearance preferences (`ui` section). `theme` selects the TUI/CLI color
/// theme; `auto` follows terminal-background detection. `org_tag` picks when
/// listings draw the `[org]` tag: `on`, `off`, or `auto` (only on accounts
/// sharing an email with another managed account).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSettings {
    pub theme: String,
    pub org_tag: String,
}

impl Default for UiSettings {
    fn default() -> Self {
        UiSettings {
            theme: "auto".into(),
            org_tag: "auto".into(),
        }
    }
}

/// Defaults for `cswap run` (`run` section); its flags override them.
///
/// `share_history`: sessions of every account read and write the one chat
/// history in `~/.claude`, so the account only decides whose quota is used.
/// Off gives each account a history of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSettings {
    pub share_history: bool,
}

impl Default for RunSettings {
    fn default() -> Self {
        RunSettings {
            share_history: true,
        }
    }
}

/// Update notification (`updates` section). `check` turns the daily lookup
/// behind the "newer version available" hint on or off; `cswap upgrade` works
/// either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateSettings {
    pub check: bool,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        UpdateSettings { check: true }
    }
}

/// Usage collection preferences (`usage` section).
///
/// `header_probe`: the usage endpoint never answers a setup-token account
/// (`cswap add-token`), so read its 5h/7d utilization from the rate-limit
/// headers of a 1-output-token Haiku request instead. Each probe is a real, if
/// tiny, request against that account's quota, sent at the normal poll cadence,
/// so it is opt-in; off leaves such accounts at "usage unavailable".
///
/// `fable_probe`: those headers report Fable's weekly limit only on a Fable
/// response, so also send a 1-output-token Fable request per poll and show its
/// row. A second opt-in because it spends Fable quota, which agreeing to a
/// Haiku token did not cover. It acts only with `header_probe` on.
///
/// `request_log`: log one INFO line per usage endpoint request (outcome, slot,
/// a token tag, process, request and cf-ray ids) so a 429 can be traced to what
/// sent it. Off by default; it adds no request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageSettings {
    pub header_probe: bool,
    pub fable_probe: bool,
    pub request_log: bool,
}

/// A setting's value, typed by its spec's kind. `None` is an unset optional.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingValue {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl SettingValue {
    fn as_f64(&self) -> Option<f64> {
        match self {
            SettingValue::Float(f) => Some(*f),
            SettingValue::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    /// The value as settings.json stores it.
    pub fn to_json(&self) -> Value {
        match self {
            SettingValue::None => Value::Null,
            SettingValue::Bool(b) => Value::Bool(*b),
            SettingValue::Int(i) => Value::from(*i),
            SettingValue::Float(f) => Value::from(*f),
            SettingValue::Str(s) => Value::String(s.clone()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Float,
    Int,
    Bool,
    Choice,
    String,
}

/// Metadata for one user-tunable settings.json key.
///
/// Single source of truth for bounds and choices: both the lenient clamp on
/// load and the strict validation in `cswap config set` ([`parse_setting_value`])
/// read from here, so the two cannot drift.
#[derive(Debug)]
pub struct SettingSpec {
    /// Top-level JSON section.
    pub section: &'static str,
    /// camelCase key inside the section.
    pub json_key: &'static str,
    /// snake_case field of the section's settings struct.
    pub field: &'static str,
    pub kind: Kind,
    pub lo: Option<f64>,
    pub hi: Option<f64>,
    pub choices: &'static [&'static str],
    pub help: &'static str,
}

impl SettingSpec {
    pub fn dotted(&self) -> String {
        format!("{}.{}", self.section, self.json_key)
    }

    pub fn default(&self) -> SettingValue {
        use SettingValue as V;
        match self.section {
            "autoswitch" => AutoSwitchSettings::default().get(self.field),
            "ui" => {
                let ui = UiSettings::default();
                V::Str(if self.field == "theme" {
                    ui.theme
                } else {
                    ui.org_tag
                })
            }
            "run" => V::Bool(RunSettings::default().share_history),
            "updates" => V::Bool(UpdateSettings::default().check),
            "usage" => {
                let u = UsageSettings::default();
                V::Bool(match self.field {
                    "header_probe" => u.header_probe,
                    "fable_probe" => u.fable_probe,
                    _ => u.request_log,
                })
            }
            _ => unreachable!(),
        }
    }
}

const fn spec(
    section: &'static str,
    json_key: &'static str,
    field: &'static str,
    kind: Kind,
    help: &'static str,
) -> SettingSpec {
    SettingSpec {
        section,
        json_key,
        field,
        kind,
        lo: None,
        hi: None,
        choices: &[],
        help,
    }
}

const fn ranged(
    json_key: &'static str,
    field: &'static str,
    kind: Kind,
    lo: f64,
    hi: f64,
    help: &'static str,
) -> SettingSpec {
    SettingSpec {
        lo: Some(lo),
        hi: Some(hi),
        ..spec("autoswitch", json_key, field, kind, help)
    }
}

const fn choice(
    section: &'static str,
    json_key: &'static str,
    field: &'static str,
    choices: &'static [&'static str],
    help: &'static str,
) -> SettingSpec {
    SettingSpec {
        choices,
        ..spec(section, json_key, field, Kind::Choice, help)
    }
}

/// Every setting, in registry order. settings.json uses camelCase keys; the
/// struct fields stay snake_case.
pub static SETTING_SPECS: &[SettingSpec] = &[
    ranged(
        "threshold",
        "threshold",
        Kind::Float,
        40.0,
        99.9,
        "Switch when the 5h window (or any window, if no weekly line) reaches this pct",
    ),
    ranged(
        "weeklyThreshold",
        "weekly_threshold",
        Kind::Float,
        50.0,
        99.9,
        "Switch line for the 7d and per-model windows (unset: threshold)",
    ),
    ranged(
        "intervalSeconds",
        "interval_seconds",
        Kind::Float,
        15.0,
        3600.0,
        "Poll interval for the cswap auto loop, in seconds",
    ),
    ranged(
        "cooldownSeconds",
        "cooldown_seconds",
        Kind::Float,
        0.0,
        86400.0,
        "Minimum seconds between proactive switches",
    ),
    ranged(
        "hysteresisPct",
        "hysteresis_pct",
        Kind::Float,
        0.0,
        50.0,
        "A target must beat the active account by this many pct of headroom",
    ),
    choice(
        "autoswitch",
        "strategy",
        "strategy",
        AUTOSWITCH_STRATEGIES,
        "How auto-switch picks the target account",
    ),
    spec(
        "autoswitch",
        "includeApiKeyAccounts",
        "include_api_key_accounts",
        Kind::Bool,
        "Allow rotating onto managed API-key accounts (bill per token)",
    ),
    ranged(
        "unhealthyTicks",
        "unhealthy_ticks",
        Kind::Int,
        1.0,
        100.0,
        "Consecutive failed polls before an account is unhealthy",
    ),
    spec(
        "autoswitch",
        "model",
        "model",
        Kind::String,
        "Also switch on these models' weekly limits (e.g. Fable, Fable,Opus, or all)",
    ),
    choice(
        "ui",
        "theme",
        "theme",
        &["dark", "light", "auto"],
        "Color theme; auto follows the terminal background",
    ),
    choice(
        "ui",
        "orgTag",
        "org_tag",
        &["auto", "on", "off"],
        "Show the [org] tag beside accounts; auto only where accounts share an email",
    ),
    spec(
        "run",
        "shareHistory",
        "share_history",
        Kind::Bool,
        "cswap run shares one chat history across accounts",
    ),
    spec(
        "updates",
        "check",
        "check",
        Kind::Bool,
        "Check once a day and print a hint when a newer release exists",
    ),
    spec(
        "usage",
        "headerProbe",
        "header_probe",
        Kind::Bool,
        "Read setup-token usage from a 1-token Haiku request's rate-limit headers (opt-in: uses quota)",
    ),
    spec(
        "usage",
        "fableProbe",
        "fable_probe",
        Kind::Bool,
        "With usage.headerProbe, also read Fable's weekly limit from a 1-token Fable request (opt-in: uses Fable quota)",
    ),
    spec(
        "usage",
        "requestLog",
        "request_log",
        Kind::Bool,
        "Log one line per usage request (slot, token tag, request id, cf-ray) to trace a 429 (opt-in)",
    ),
];

fn find_spec(dotted: &str) -> Option<&'static SettingSpec> {
    SETTING_SPECS.iter().find(|s| s.dotted() == dotted)
}

fn specs_in(section: &str) -> impl Iterator<Item = &'static SettingSpec> + '_ {
    SETTING_SPECS.iter().filter(move |s| s.section == section)
}

/// Every key the loaders read in `section`. Anything else in it is read by
/// nothing.
fn section_keys(section: &str) -> Option<Vec<&'static str>> {
    SECTIONS
        .contains(&section)
        .then(|| specs_in(section).map(|s| s.json_key).collect())
}

/// How alike two names must be (difflib ratio, compared without case) before
/// one is offered as the spelling the other meant. 0.9 admits one wrong,
/// missing or extra character in all but the shortest names, and another word
/// separator ("weekly_threshold"). A name that only shares a word with a real
/// key ("maxThreshold", "holdSeconds") scores below it.
const TYPO_CUTOFF: f64 = 0.9;

/// A shortened name scores too low for that and is matched as a prefix:
/// "interval" and "cooldown", which are `cswap auto` flag names, for
/// intervalSeconds and cooldownSeconds. Shorter than this is not a name.
const PREFIX_MIN_LENGTH: usize = 3;

/// A key in settings.json that nothing reads, so it changes nothing.
///
/// `dotted` is `section.key` for a key inside a known section and the bare name
/// for a top-level key that is not a section. `suggestion` is the valid name it
/// most resembles, when one is close enough to be a typo. The two are equal for
/// a setting written flat at the top level (`"autoswitch.threshold": 80`): the
/// right name in the wrong place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrecognizedKey {
    pub dotted: String,
    pub suggestion: Option<String>,
}

impl UnrecognizedKey {
    pub fn new(dotted: &str, suggestion: Option<&str>) -> Self {
        UnrecognizedKey {
            dotted: dotted.into(),
            suggestion: suggestion.map(Into::into),
        }
    }

    /// One line naming the key. The key is the file's own text, so it is
    /// quoted: a stray space or a newline in it stays visible and on one line.
    pub fn describe(&self) -> String {
        let hint = match &self.suggestion {
            None => String::new(),
            Some(s) if *s == self.dotted => {
                let (section, key) = self.dotted.split_once('.').unwrap_or((&self.dotted, ""));
                format!(
                    "; it belongs inside {} as {}",
                    py_str_repr(section),
                    py_str_repr(key)
                )
            }
            Some(s) => format!("; did you mean {s}?"),
        };
        format!(
            "{} is not a key this version reads, so it has no effect{hint}",
            py_str_repr(&self.dotted)
        )
    }
}

/// Python's `repr()` of a string.
fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python's `repr()` of a JSON value, for log lines.
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => py_str_repr(s),
        other => other.to_string(),
    }
}

fn py_repr_setting(v: &SettingValue) -> String {
    py_repr(&v.to_json())
}

pub fn settings_path(backup_root: &Path) -> PathBuf {
    backup_root.join(SETTINGS_FILENAME)
}

/// Change token for the effective settings: both files' mtimes.
pub fn settings_stamp(backup_root: &Path) -> (Option<SystemTime>, Option<SystemTime>) {
    let mtime = |p: PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    (
        mtime(settings_path(backup_root)),
        mtime(backup_root.join(LOCAL_SETTINGS_FILENAME)),
    )
}

/// The file a settings write lands in: `settings.local.json` once someone has
/// created it, else `settings.json`. A dangling link counts, as it does for
/// [`atomic_write_json`].
pub fn settings_write_path(backup_root: &Path) -> PathBuf {
    let local = backup_root.join(LOCAL_SETTINGS_FILENAME);
    if std::fs::symlink_metadata(&local).is_ok() {
        local
    } else {
        settings_path(backup_root)
    }
}

/// `base` with `local` laid over it, one level under each section.
fn overlay(base: Map<String, Value>, local: Map<String, Value>) -> Map<String, Value> {
    let mut out = base;
    for (key, value) in local {
        let merged = match (out.get(&key), value) {
            (Some(Value::Object(old)), Value::Object(new)) => {
                let mut m = old.clone();
                m.extend(new);
                Value::Object(m)
            }
            (_, value) => value,
        };
        out.insert(key, merged);
    }
    out
}

/// Split a comma-separated model list, trimmed and case-insensitively deduped
/// (first spelling wins). Shared by the auto engine and the manual switch
/// strategies so both read `autoswitch.model` identically.
pub fn parse_model_names(value: Option<&str>) -> Vec<String> {
    let mut seen: Vec<(String, String)> = Vec::new();
    for part in value.unwrap_or_default().split(',') {
        let name = part.trim();
        let lower = name.to_lowercase();
        if !name.is_empty() && !seen.iter().any(|(l, _)| *l == lower) {
            seen.push((lower, name.to_owned()));
        }
    }
    seen.into_iter().map(|(_, n)| n).collect()
}

const BOOL_WORDS: &[(&str, bool)] = &[
    ("true", true),
    ("1", true),
    ("yes", true),
    ("false", false),
    ("0", false),
    ("no", false),
];

fn bool_word(s: &str) -> Option<bool> {
    let s = s.trim().to_lowercase();
    BOOL_WORDS.iter().find(|(w, _)| *w == s).map(|(_, b)| *b)
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// One autoswitch value clamped into its spec: out-of-range numbers to the
/// bound, a bad type to the default.
fn clamp_value(spec: &SettingSpec, value: &Value) -> SettingValue {
    let default = spec.default();
    match spec.kind {
        Kind::Float | Kind::Int => {
            // A non-finite float is garbage too: a NaN line would silently
            // never be crossed. A boolean is not a number here.
            let Some(n) = value.as_f64().filter(|f| f.is_finite()) else {
                return default;
            };
            let (lo, hi) = (spec.lo.unwrap_or(f64::MIN), spec.hi.unwrap_or(f64::MAX));
            let clamped = n.max(lo).min(hi);
            if spec.kind == Kind::Int {
                SettingValue::Int(clamped as i64)
            } else {
                SettingValue::Float(clamped)
            }
        }
        Kind::Bool => match value {
            // Never truthiness of a string: "false" is a non-empty string, so
            // a hand-edited quoted "false" would switch the flag on. A quoted
            // boolean is read by the same words `cswap config set` accepts;
            // anything else reverts to the default.
            Value::String(s) => match bool_word(s) {
                Some(b) => SettingValue::Bool(b),
                None => {
                    log::warn!(
                        "settings.json: {} expects a boolean, got {}; using {}",
                        spec.dotted(),
                        py_repr(value),
                        py_repr_setting(&default)
                    );
                    default
                }
            },
            other => SettingValue::Bool(truthy(other)),
        },
        // A non-empty string keeps as-is; anything else reverts to the
        // default (None), so a null or garbage value disables the filter.
        Kind::String => match value {
            Value::String(s) if !s.is_empty() => SettingValue::Str(s.clone()),
            _ => default,
        },
        Kind::Choice => match value {
            Value::String(s) if spec.choices.contains(&s.as_str()) => SettingValue::Str(s.clone()),
            _ => {
                log::warn!(
                    "settings.json: unsupported {} {}; using {}",
                    spec.dotted(),
                    py_repr(value),
                    py_repr_setting(&default)
                );
                default
            }
        },
    }
}

/// Autoswitch settings from raw values, clamped into the spec ranges.
fn clamp_autoswitch(get: impl Fn(&SettingSpec) -> Value) -> AutoSwitchSettings {
    let mut out = AutoSwitchSettings::default();
    for spec in specs_in("autoswitch") {
        out.set(spec.field, clamp_value(spec, &get(spec)));
    }
    out
}

/// `settings.json` with the `settings.local.json` beside it laid over it.
pub fn read_raw(path: &Path) -> Map<String, Value> {
    overlay(
        read_file(path),
        read_file(&path.with_file_name(LOCAL_SETTINGS_FILENAME)),
    )
}

fn read_file(path: &Path) -> Map<String, Value> {
    let parsed = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Map::new(),
        Err(e) => Err(e.to_string()),
        Ok(text) => {
            let text = text.trim();
            let text = if text.is_empty() { "{}" } else { text };
            serde_json::from_str::<Value>(&python_json_compat(text)).map_err(|e| e.to_string())
        }
    };
    match parsed {
        Err(e) => {
            log::warn!("Could not read {} ({e}); using defaults", path.display());
            Map::new()
        }
        Ok(Value::Object(map)) => map,
        Ok(_) => {
            log::warn!("{} is not a JSON object; using defaults", path.display());
            Map::new()
        }
    }
}

/// Rewrite the JSON Python's `json` accepts and serde_json does not into what
/// clamps the same way: `NaN`/`Infinity`/`-Infinity` and floats that overflow
/// to infinity become `null`; an integer past `f64` becomes ±1e308.
fn python_json_compat(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < b.len() {
        let c = b[i];
        if in_string {
            let start = i;
            if c == b'\\' {
                i += 2.min(b.len() - i);
            } else {
                if c == b'"' {
                    in_string = false;
                }
                i += 1;
            }
            out.push_str(&text[start..i]);
            continue;
        }
        let rest = &text[i..];
        if c == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
        } else if let Some(lit) = ["NaN", "Infinity", "-Infinity"]
            .into_iter()
            .find(|l| rest.starts_with(l))
        {
            out.push_str("null");
            i += lit.len();
        } else if c == b'-' || c.is_ascii_digit() {
            let len = rest
                .bytes()
                .take_while(|c| c.is_ascii_digit() || b"+-.eE".contains(c))
                .count();
            let token = &rest[..len];
            let is_float = token.bytes().any(|c| b".eE".contains(&c));
            let replacement = if is_float {
                match token.parse::<f64>() {
                    Ok(f) if !f.is_finite() => Some("null"),
                    _ => None,
                }
            } else if token.parse::<i64>().is_err()
                && token.parse::<u64>().is_err()
                && token
                    .trim_start_matches('-')
                    .bytes()
                    .all(|c| c.is_ascii_digit())
                && token.trim_start_matches('-').len() > 1
            {
                Some(if token.starts_with('-') {
                    "-1e308"
                } else {
                    "1e308"
                })
            } else {
                None
            };
            out.push_str(replacement.unwrap_or(token));
            i += len.max(1);
        } else {
            // Copy one whole character (multi-byte safe).
            let ch = rest.chars().next().unwrap_or_default();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Python's `difflib.SequenceMatcher(None, a, b).ratio()` (no junk; autojunk
/// only applies from 200 characters, past any setting name).
fn sequence_ratio(a: &[char], b: &[char]) -> f64 {
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    let mut b2j: std::collections::HashMap<char, Vec<usize>> = std::collections::HashMap::new();
    for (j, c) in b.iter().enumerate() {
        b2j.entry(*c).or_default().push(j);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0);
        let mut j2len: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        for (i, ch) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut new = std::collections::HashMap::new();
            for &j in b2j.get(ch).map(Vec::as_slice).unwrap_or_default() {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j.checked_sub(1).and_then(|p| j2len.get(&p)).unwrap_or(&0) + 1;
                new.insert(j, k);
                if k > bestsize {
                    (besti, bestj, bestsize) = (i + 1 - k, j + 1 - k, k);
                }
            }
            j2len = new;
        }
        (besti, bestj, bestsize)
    };
    let mut matched = 0;
    let mut queue = vec![(0, a.len(), 0, b.len())];
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            matched += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    2.0 * matched as f64 / total as f64
}

/// The valid name `name` most resembles, or `None` when none is close: the
/// only one it is a prefix of, else the nearest spelling (as
/// `difflib.get_close_matches(n=1)` picks it, ties to the greater name).
fn nearest(name: &str, valid: &[&str]) -> Option<String> {
    let lowered = name.to_lowercase();
    let by_lower: Vec<(String, &str)> = valid.iter().map(|v| (v.to_lowercase(), *v)).collect();
    if lowered.chars().count() >= PREFIX_MIN_LENGTH {
        let longer: Vec<&str> = by_lower
            .iter()
            .filter(|(low, _)| low.starts_with(&lowered))
            .map(|(_, v)| *v)
            .collect();
        if let [only] = longer[..] {
            return Some(only.to_owned());
        }
    }
    let word: Vec<char> = lowered.chars().collect();
    let mut best: Option<(f64, &String, &str)> = None;
    for (low, v) in &by_lower {
        let score = sequence_ratio(&low.chars().collect::<Vec<_>>(), &word);
        if score >= TYPO_CUTOFF && best.is_none_or(|(s, l, _)| score > s || (score == s && low > l))
        {
            best = Some((score, low, v));
        }
    }
    best.map(|(_, _, v)| v.to_owned())
}

/// Keys in a parsed settings file that no loader reads, in file order.
fn unrecognized(raw: &Map<String, Value>) -> Vec<UnrecognizedKey> {
    let mut found = Vec::new();
    for (name, value) in raw {
        if name == "schemaVersion" {
            continue;
        }
        match section_keys(name) {
            None => {
                // A dotted setting name here is the spelling `cswap config`
                // prints, written as one flat key.
                let suggestion = if find_spec(name).is_some() {
                    Some(name.clone())
                } else {
                    nearest(name, SECTIONS)
                };
                found.push(UnrecognizedKey {
                    dotted: name.clone(),
                    suggestion,
                });
            }
            Some(known) => {
                if let Value::Object(section) = value {
                    for key in section.keys() {
                        if !known.contains(&key.as_str()) {
                            found.push(UnrecognizedKey {
                                dotted: format!("{name}.{key}"),
                                suggestion: nearest(key, &known).map(|n| format!("{name}.{n}")),
                            });
                        }
                    }
                }
            }
        }
    }
    found
}

/// Keys in settings.json that nothing reads: a typo'd or misplaced key, or one
/// written by another version. They survive every write; they just do nothing,
/// which the file alone does not show.
pub fn unrecognized_keys(backup_root: &Path) -> Vec<UnrecognizedKey> {
    unrecognized(&read_raw(&settings_path(backup_root)))
}

/// Log one warning per key [`unrecognized_keys`] finds.
///
/// For a process that keeps running to call once as it starts, not for the
/// loaders: they run on every command, so a key left in the file would add a
/// line to the log each time.
pub fn log_unrecognized_keys(backup_root: &Path) {
    for item in unrecognized_keys(backup_root) {
        log::warn!("settings.json: {}", item.describe());
    }
}

fn section<'a>(raw: &'a Map<String, Value>, name: &str) -> Option<&'a Map<String, Value>> {
    raw.get(name).and_then(Value::as_object)
}

/// The autoswitch section; a missing or corrupt file or field gives defaults.
pub fn load_settings(backup_root: &Path) -> AutoSwitchSettings {
    let raw = read_raw(&settings_path(backup_root));
    let Some(section) = section(&raw, "autoswitch") else {
        return AutoSwitchSettings::default();
    };
    clamp_autoswitch(|spec| {
        section
            .get(spec.json_key)
            .cloned()
            .unwrap_or_else(|| spec.default().to_json())
    })
}

fn load_choice(section: &Map<String, Value>, spec: &SettingSpec) -> String {
    let default = spec.default();
    match section.get(spec.json_key) {
        None => {}
        Some(Value::String(s)) if spec.choices.contains(&s.as_str()) => return s.clone(),
        Some(other) => log::warn!(
            "settings.json: unsupported {} {}; using {}",
            spec.dotted(),
            py_repr(other),
            py_repr_setting(&default)
        ),
    }
    match default {
        SettingValue::Str(s) => s,
        _ => unreachable!(),
    }
}

/// The ui section; a missing or corrupt file or a bad value gives its default.
pub fn load_ui_settings(backup_root: &Path) -> UiSettings {
    let raw = read_raw(&settings_path(backup_root));
    let Some(section) = section(&raw, "ui") else {
        return UiSettings::default();
    };
    let spec = |k| find_spec(k).expect("registered");
    UiSettings {
        theme: load_choice(section, spec("ui.theme")),
        org_tag: load_choice(section, spec("ui.orgTag")),
    }
}

/// The run section; a missing or corrupt file or a non-boolean gives the default.
pub fn load_run_settings(backup_root: &Path) -> RunSettings {
    match explicit_share_history(backup_root) {
        Some(share_history) => RunSettings { share_history },
        None => RunSettings::default(),
    }
}

/// `run.shareHistory` as the user set it; `None` when they never did.
///
/// [`load_run_settings`] answers "what applies"; this answers "who decided".
/// The two differ where it matters: a default that cannot be honoured (history
/// sharing on Windows) is dropped silently while a setting someone wrote earns
/// a warning, and only a user who never chose is told that sharing is the
/// default. A value that is not a boolean counts as never set.
pub fn explicit_share_history(backup_root: &Path) -> Option<bool> {
    let raw = read_raw(&settings_path(backup_root));
    section(&raw, "run")?.get("shareHistory")?.as_bool()
}

/// The updates section; a missing or corrupt file or a non-boolean gives the default.
pub fn load_update_settings(backup_root: &Path) -> UpdateSettings {
    let raw = read_raw(&settings_path(backup_root));
    let default = UpdateSettings::default();
    let Some(section) = section(&raw, "updates") else {
        return default;
    };
    match section.get("check") {
        None => default,
        Some(Value::Bool(check)) => UpdateSettings { check: *check },
        Some(other) => {
            log::warn!(
                "settings.json: updates.check {} is not true or false; using {}",
                py_repr(other),
                py_repr(&Value::Bool(default.check))
            );
            default
        }
    }
}

/// The usage section; a missing or corrupt file gives defaults, and a
/// non-boolean value gives that key's default.
pub fn load_usage_settings(backup_root: &Path) -> UsageSettings {
    let raw = read_raw(&settings_path(backup_root));
    let mut out = UsageSettings::default();
    let Some(section) = section(&raw, "usage") else {
        return out;
    };
    for spec in specs_in("usage") {
        let slot = match spec.field {
            "header_probe" => &mut out.header_probe,
            "fable_probe" => &mut out.fable_probe,
            _ => &mut out.request_log,
        };
        match section.get(spec.json_key) {
            None => {}
            Some(Value::Bool(b)) => *slot = *b,
            Some(other) => log::warn!(
                "settings.json: usage.{} must be true or false, got {}; using {}",
                spec.json_key,
                py_repr(other),
                py_repr(&Value::Bool(*slot))
            ),
        }
    }
    out
}

/// Write the autoswitch section, preserving unknown keys and sections.
pub fn save_settings(env: &Env, backup_root: &Path, settings: &AutoSwitchSettings) -> Result<()> {
    let path = settings_write_path(backup_root);
    let mut raw = read_file(&path);
    stamp_schema_version(&mut raw);
    let mut section = match raw.get("autoswitch") {
        Some(Value::Object(s)) => s.clone(),
        _ => Map::new(),
    };
    for spec in specs_in("autoswitch") {
        section.insert(spec.json_key.into(), settings.get(spec.field).to_json());
    }
    raw.insert("autoswitch".into(), Value::Object(section));
    atomic_write_json(env, &path, &raw)
}

/// Keep the file's `schemaVersion`, or stamp the current one, without moving
/// the key.
fn stamp_schema_version(raw: &mut Map<String, Value>) {
    if !raw.contains_key("schemaVersion") {
        raw.insert("schemaVersion".into(), Value::from(SETTINGS_SCHEMA_VERSION));
    }
}

/// Look up a spec by dotted key; an unknown key fails with the valid list.
pub fn setting_spec(dotted_key: &str) -> Result<&'static SettingSpec> {
    find_spec(dotted_key).ok_or_else(|| {
        let valid: Vec<String> = SETTING_SPECS.iter().map(SettingSpec::dotted).collect();
        Error::Config(format!(
            "unknown setting '{dotted_key}'\nValid keys: {}",
            valid.join(", ")
        ))
    })
}

/// Strictly parse a command-line string for `cswap config set`.
///
/// Unlike the forgiving clamp on load, an out-of-range or mistyped value fails,
/// so the user learns about the problem when setting it, not by silently
/// degraded behaviour at `cswap auto` time.
pub fn parse_setting_value(spec: &SettingSpec, raw_value: &str) -> Result<SettingValue> {
    let dotted = spec.dotted();
    match spec.kind {
        // Never truthiness of a string: "false" is non-empty.
        Kind::Bool => bool_word(raw_value).map(SettingValue::Bool).ok_or_else(|| {
            Error::Config(format!(
                "{dotted} expects true or false (or 1/0, yes/no), got '{raw_value}'"
            ))
        }),
        Kind::Choice => {
            if spec.choices.contains(&raw_value) {
                Ok(SettingValue::Str(raw_value.into()))
            } else {
                Err(Error::Config(format!(
                    "{dotted} must be one of: {}",
                    spec.choices.join(", ")
                )))
            }
        }
        Kind::String => {
            let value = raw_value.trim();
            if value.is_empty() {
                Err(Error::Config(format!(
                    "{dotted} expects a non-empty value; use 'cswap config unset {dotted}' to clear it"
                )))
            } else {
                Ok(SettingValue::Str(value.into()))
            }
        }
        Kind::Int | Kind::Float => {
            let text = raw_value.trim();
            let (lo, hi) = (spec.lo.unwrap_or(f64::MIN), spec.hi.unwrap_or(f64::MAX));
            let out_of_range = || {
                Error::Config(format!(
                    "{dotted} must be between {} and {}",
                    format_setting_value(&SettingValue::Float(lo)),
                    format_setting_value(&SettingValue::Float(hi))
                ))
            };
            let parsed = if spec.kind == Kind::Int {
                match text.parse::<i64>() {
                    Ok(i) => Some(SettingValue::Int(i)),
                    // An integer past i64 is still an integer: out of range.
                    Err(_) if is_integer_literal(text) => return Err(out_of_range()),
                    Err(_) => None,
                }
            } else {
                text.parse::<f64>().ok().map(SettingValue::Float)
            };
            let Some(value) = parsed else {
                let noun = if spec.kind == Kind::Int {
                    "an integer"
                } else {
                    "a number"
                };
                // An optional number has no spelling for "unset" here; point at
                // the command that clears it instead.
                let hint = if spec.default() == SettingValue::None {
                    format!("; use 'cswap config unset {dotted}' to clear it")
                } else {
                    String::new()
                };
                return Err(Error::Config(format!(
                    "{dotted} expects {noun}, got '{raw_value}'{hint}"
                )));
            };
            let n = value.as_f64().unwrap_or(f64::NAN);
            if !(lo <= n && n <= hi) {
                return Err(out_of_range());
            }
            Ok(value)
        }
    }
}

fn is_integer_literal(s: &str) -> bool {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())
}

/// Render a settings value the way settings.json writes it.
pub fn format_setting_value(value: &SettingValue) -> String {
    match value {
        SettingValue::None => "(none)".into(),
        SettingValue::Bool(b) => b.to_string(),
        SettingValue::Int(i) => i.to_string(),
        SettingValue::Float(f) if f.fract() == 0.0 && f.is_finite() => format!("{}", *f as i128),
        SettingValue::Float(f) => format!("{f}"),
        SettingValue::Str(s) => s.clone(),
    }
}

/// Raw read for the config write path: a corrupt file is an error, never `{}`.
///
/// [`read_raw`]'s degrade-to-defaults is right for reads, but a
/// read-modify-write starting from `{}` would replace a malformed (and maybe
/// hand-recoverable) file with a near-empty one.
fn read_raw_for_write(path: &Path) -> Result<Map<String, Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => {
            return Err(Error::Config(format!(
                "could not read {}: {e}",
                path.display()
            )));
        }
    };
    let text = text.trim();
    // A touched, empty file is {}.
    let text = if text.is_empty() { "{}" } else { text };
    match serde_json::from_str::<Value>(text) {
        Err(e) => Err(Error::Config(format!(
            "{} is not valid JSON ({e}); fix or delete it before changing settings",
            path.display()
        ))),
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(Error::Config(format!(
            "{} is not a JSON object; fix or delete it before changing settings",
            path.display()
        ))),
    }
}

/// Validate and persist one key for `cswap config set`; returns the value.
///
/// Writes only the given key (plus `schemaVersion`), deliberately not
/// [`save_settings`], which writes every known key and would freeze the current
/// defaults into the file, pinning users to them if a later version changes a
/// default. Unknown keys and sections in the file survive.
pub fn set_setting(
    env: &Env,
    backup_root: &Path,
    dotted_key: &str,
    raw_value: &str,
) -> Result<SettingValue> {
    let spec = setting_spec(dotted_key)?;
    let value = parse_setting_value(spec, raw_value)?;
    let path = settings_write_path(backup_root);
    let mut raw = read_raw_for_write(&path)?;
    stamp_schema_version(&mut raw);
    let mut section = match raw.get(spec.section) {
        Some(Value::Object(s)) => s.clone(),
        _ => Map::new(),
    };
    section.insert(spec.json_key.into(), value.to_json());
    raw.insert(spec.section.into(), Value::Object(section));
    atomic_write_json(env, &path, &raw)?;
    Ok(value)
}

/// Remove one key from the file writes land in; `false` (and no write) when it
/// is not set there.
pub fn unset_setting(env: &Env, backup_root: &Path, dotted_key: &str) -> Result<bool> {
    let spec = setting_spec(dotted_key)?;
    let path = settings_write_path(backup_root);
    let mut raw = read_raw_for_write(&path)?;
    let Some(Value::Object(section)) = raw.get_mut(spec.section) else {
        return Ok(false);
    };
    if section.shift_remove(spec.json_key).is_none() {
        return Ok(false);
    }
    if section.is_empty() {
        raw.shift_remove(spec.section);
    }
    stamp_schema_version(&mut raw);
    atomic_write_json(env, &path, &raw)?;
    Ok(true)
}

/// (spec, effective value, explicitly set?) per key, in registry order.
///
/// "Set" means the key is present in the merged settings.json plus
/// settings.local.json (an explicit value equal to the default still counts),
/// so `cswap config`'s "(default)" marker reflects the files, not value
/// equality.
pub fn effective_settings(backup_root: &Path) -> Vec<(&'static SettingSpec, SettingValue, bool)> {
    use SettingValue as V;
    let raw = read_raw(&settings_path(backup_root));
    let auto = load_settings(backup_root);
    let ui = load_ui_settings(backup_root);
    let run = load_run_settings(backup_root);
    let updates = load_update_settings(backup_root);
    let usage = load_usage_settings(backup_root);
    SETTING_SPECS
        .iter()
        .map(|spec| {
            let value = match (spec.section, spec.field) {
                ("autoswitch", f) => auto.get(f),
                ("ui", "theme") => V::Str(ui.theme.clone()),
                ("ui", _) => V::Str(ui.org_tag.clone()),
                ("run", _) => V::Bool(run.share_history),
                ("updates", _) => V::Bool(updates.check),
                (_, "header_probe") => V::Bool(usage.header_probe),
                (_, "fable_probe") => V::Bool(usage.fable_probe),
                _ => V::Bool(usage.request_log),
            };
            let is_set = section(&raw, spec.section).is_some_and(|s| s.contains_key(spec.json_key));
            (spec, value, is_set)
        })
        .collect()
}

/// `cswap auto`'s flags that override settings; `None` leaves a setting alone.
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub threshold: Option<f64>,
    pub weekly_threshold: Option<f64>,
    pub interval: Option<f64>,
    pub cooldown: Option<f64>,
    pub include_api_key_accounts: Option<bool>,
    pub model: Option<String>,
    pub strategy: Option<String>,
}

/// Overlay the given command-line overrides onto `settings`, clamped.
pub fn merged_with_cli(settings: &AutoSwitchSettings, args: &CliOverrides) -> AutoSwitchSettings {
    let overrides: [(&str, Option<Value>); 7] = [
        ("threshold", args.threshold.map(Value::from)),
        ("weekly_threshold", args.weekly_threshold.map(Value::from)),
        ("interval_seconds", args.interval.map(Value::from)),
        ("cooldown_seconds", args.cooldown.map(Value::from)),
        (
            "include_api_key_accounts",
            args.include_api_key_accounts.map(Value::from),
        ),
        ("model", args.model.clone().map(Value::from)),
        ("strategy", args.strategy.clone().map(Value::from)),
    ];
    if overrides.iter().all(|(_, v)| v.is_none()) {
        return settings.clone();
    }
    clamp_autoswitch(|spec| {
        overrides
            .iter()
            .find(|(f, _)| *f == spec.field)
            .and_then(|(_, v)| v.clone())
            .unwrap_or_else(|| settings.get(spec.field).to_json())
    })
}

/// serde_json's pretty printer with Python `json.dumps(indent=2)`'s
/// `ensure_ascii`: every character outside printable ASCII is a `\uXXXX` escape.
struct PyFormatter(serde_json::ser::PrettyFormatter<'static>);

impl serde_json::ser::Formatter for PyFormatter {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        for c in fragment.chars() {
            if (' '..='~').contains(&c) {
                w.write_all(&[c as u8])?;
            } else {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    write!(w, "\\u{u:04x}")?;
                }
            }
        }
        Ok(())
    }
    fn begin_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_array(w)
    }
    fn end_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array(w)
    }
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_array_value(w, first)
    }
    fn end_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array_value(w)
    }
    fn begin_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object(w)
    }
    fn end_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object(w)
    }
    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_object_key(w, first)
    }
    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object_value(w)
    }
    fn end_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_value(w)
    }
}

/// `data` as Python's `json.dumps(data, indent=2)` writes it.
pub fn dumps_python(data: &Value) -> String {
    let mut buf = Vec::new();
    let fmt = PyFormatter(serde_json::ser::PrettyFormatter::with_indent(b"  "));
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    serde::Serialize::serialize(data, &mut ser).expect("a Value always serializes");
    String::from_utf8(buf).expect("ensure_ascii output is ASCII")
}

/// Atomically write JSON with the backup dir's 0600/0700 modes.
///
/// Shared by settings.json and the autoswitch state file (and any future
/// machine-local state files beside them).
///
/// **Writes THROUGH a symlink, never over it.** A rename swaps a directory
/// entry and does not follow links, so renaming onto a symlinked path detaches
/// the link: the write succeeds, the content is right, and the link target
/// silently stops receiving updates until something restores the link (a
/// dotfiles deploy), taking every change written since with it. So:
///
/// - The temp file is created beside the RESOLVED target, so the rename stays
///   on one filesystem and remains atomic (beside the link it would hit EXDEV
///   whenever the target lives on another mount).
/// - The 0700 hardening stays on the directory cswap owns. Applying it to the
///   resolved parent would narrow a directory belonging to something else, and
///   fail outright when that parent is not ours to chmod. The written file
///   still gets 0600 from creation, so the content is never exposed.
/// - A dangling link writes where it points, when the directory it points
///   into exists (`fsutil::publish_target` refuses a missing one).
pub fn atomic_write_json(env: &Env, path: &Path, data: &Map<String, Value>) -> Result<()> {
    let target = fsutil::publish_target(path)?;
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        env.check_write(parent)?;
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        use std::os::unix::fs::PermissionsExt;
        // `path`'s parent, NOT the target's: see above.
        env.check_write(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    let text = dumps_python(&Value::Object(data.clone()));
    fsutil::atomic_write_text(env, &target, &text, WriteOptions::default())
}

#[cfg(test)]
mod tests;
