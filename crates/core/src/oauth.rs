//! OAuth token management and the usage API for Claude Code accounts. Ports
//! `oauth.py`.
//!
//! Requests go through [`OAuthClient`] (token refresh, profile, usage
//! endpoint, header probe); everything else here is pure: reading credential
//! JSON, normalising usage readings, the windows a decision is made on, and
//! the countdown and clock strings every view prints.
//!
//! Usage readings are JSON objects ([`serde_json::Value`]), exactly the
//! dicts the Python version stores and exports, so the usage store and the
//! `--json` output keep their shape.

use std::collections::HashSet;
use std::io::IsTerminal;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::http::{self, Cause, Headers, Request, Response, Stage, TransportError};
use crate::{Env, poll_policy, pyjson};

pub const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";
pub const OAUTH_EXPIRY_BUFFER_MS: i64 = 5 * 60 * 1000;
pub const OAUTH_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const OAUTH_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
pub const OAUTH_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const USER_AGENT: &str = "claude-swap/1.0";

const PLATFORM_ORIGIN: &str = "https://platform.claude.com";
const API_ORIGIN: &str = "https://api.anthropic.com";
const TOKEN_PATH: &str = "/v1/oauth/token";
const PROFILE_PATH: &str = "/api/oauth/profile";
const USAGE_PATH: &str = "/api/oauth/usage";
const PROBE_PATH: &str = "/v1/messages";

/// The refresh's default budget. Callers holding a lock others wait on pass
/// one comfortably inside the contenders' acquire timeout.
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
/// One bounded call: the profile lookup may only add latency, never hang a switch.
pub const PROFILE_TIMEOUT: Duration = Duration::from_secs(5);
pub const USAGE_TIMEOUT: Duration = Duration::from_secs(5);
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// What `claude setup-token` grants (and what `cswap add-token` stores). Such
/// a token can run inference but cannot read the usage endpoint.
pub const SETUP_TOKEN_SCOPES: &[&str] = &["user:inference"];

/// The header probe: a 1-output-token Haiku request whose response headers
/// carry the account's unified 5h/7d utilization. The undated id names the
/// current Haiku generation rather than a dated snapshot, which retires
/// sooner; once a model is gone the probe fails with http-404 and the account
/// shows its usage as unavailable until the id is updated.
pub const USAGE_PROBE_URL: &str = "https://api.anthropic.com/v1/messages";
pub const USAGE_PROBE_MODEL: &str = "claude-haiku-5-5";
pub const USAGE_PROBE_API_VERSION: &str = "2023-06-01";
/// OAuth inference requests are only accepted with Claude Code's system prompt.
pub const USAGE_PROBE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
/// The unified headers carry a per-model weekly bucket only on responses to
/// that model's own requests: a Haiku probe never sees Fable's `7d_oi`. So,
/// with `usage.fableProbe` on, a second, best-effort 1-token probe per scoped
/// model reads just that bucket (see `add_scoped_limits`).
/// Model id -> the unified header prefix of the bucket its responses carry.
/// Sonnet and Opus probes carry no per-model bucket (checked 2026-11), so they
/// are not probed; a new bucket needs its model and prefix here and its
/// display name and claim in [`UNIFIED_SCOPED_WINDOWS`].
pub const USAGE_PROBE_SCOPED_MODELS: &[(&str, &str)] = &[("claude-fable-5-1", "7d_oi")];

/// Marks a usage reading taken from rate-limit headers (`usage["source"]`).
/// The headers can omit a window the endpoint reports, so such a reading
/// gates decisions only when it is complete (see [`relevant_windows`]).
pub const USAGE_SOURCE_HEADERS: &str = "headers";

/// Unified rate-limit header prefix -> usage API window key.
const UNIFIED_WINDOWS: &[(&str, &str)] = &[("5h", "five_hour"), ("7d", "seven_day")];
/// Per-model weekly buckets in the unified headers, by header prefix: the
/// model display name the usage API's `weekly_scoped` limits use, so
/// `autoswitch.model` matches them the same way, and the representative claim
/// the headers give when that bucket is the limit their status is about.
/// `7d_oi` is Fable's weekly window; Claude Code 2.1.322 labels its claim the
/// "Fable limit".
pub const UNIFIED_SCOPED_WINDOWS: &[(&str, &str, &str)] =
    &[("7d_oi", "Fable", "seven_day_overage_included")];

/// Label of the 5-hour window as [`relevant_windows`] reports it. The only
/// window that is NOT weekly: every consumer that treats the 5h window
/// differently (`lines::window_line`, the TUI's per-row switch-line tick)
/// keys on this constant.
pub const FIVE_HOUR_LABEL: &str = "5h";
/// Label of the window a refused header probe adds (see [`relevant_windows`]).
pub const REJECTED_LABEL: &str = "rejected";

/// How far ahead a stored login's expiry is worth showing. Claude Code's own
/// notice fires inside the last three days; a week leaves time to plan the
/// re-logins of several accounts without every view nagging for a month.
pub const LOGIN_DUE_WITHIN_S: f64 = 7.0 * 86400.0;

/// The token endpoint's error codes (RFC 6749 section 5.2). A refresh failure
/// is logged with one of these or as unrecognised, never with the reply text.
const OAUTH_ERROR_CODES: &[&str] = &[
    "invalid_request",
    "invalid_client",
    "invalid_grant",
    "unauthorized_client",
    "unsupported_grant_type",
    "invalid_scope",
];

/// Refresh failures that will not resolve by retrying THIS pass, so the
/// caller must not fall through to the usage endpoint with the known-expired
/// token. `consume-busy` belongs here because the retry re-enters the same
/// gate, finds it still held, and the distinct kind would arrive as generic
/// "refresh-failed" — hiding it, and spending a guaranteed 401 per pass to
/// learn nothing. `live-login` is the gate declining a grant the live login
/// also holds; the retry would be declined the same way.
pub const DETERMINISTIC_REFRESH_ERRORS: &[&str] = &[
    "store-unmirrored",
    "invalid_client",
    "consume-busy",
    "stash-unreadable",
    "live-login",
];

// ---------------------------------------------------------------------------
// Python value semantics the port relies on.

/// Python truthiness of a JSON value.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn truthy_opt(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

/// `isinstance(v, (int, float))`: a number, or a bool (a Python `int`).
pub(crate) fn number_like(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// `float(v)`: numbers, bools and numeric strings.
fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::String(s) => py_float_str(s),
        other => number_like(Some(other)),
    }
}

/// `float(s)` for a string: surrounding whitespace allowed, `inf`/`nan` read.
fn py_float_str(s: &str) -> Option<f64> {
    s.trim().replace('_', "").parse::<f64>().ok()
}

/// A finite float as a JSON number (Python keeps it a float).
fn json_f64(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
}

pub(crate) fn epoch_secs(t: SystemTime) -> f64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

fn utc_from_ts(ts: f64) -> Option<DateTime<Utc>> {
    if !ts.is_finite() {
        return None;
    }
    let micros = (ts * 1e6).round();
    if micros.abs() > 9.0e18 {
        return None;
    }
    let dt = DateTime::<Utc>::from_timestamp_micros(micros as i64)?;
    (1..=9999)
        .contains(&chrono::Datelike::year(&dt))
        .then_some(dt)
}

/// `datetime.fromtimestamp(ts, tz=timezone.utc).isoformat()`.
pub fn iso_from_ts(ts: f64) -> Option<String> {
    utc_from_ts(ts).map(|dt| python_isoformat(&dt))
}

fn python_isoformat(dt: &DateTime<Utc>) -> String {
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        format!("{}.{micros:06}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"))
    }
}

/// A timestamp as `datetime.fromisoformat` (Python 3.11) reads it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum IsoTime {
    Aware(DateTime<FixedOffset>),
    /// No UTC offset: comparing it with an aware time raises `TypeError`,
    /// and `.timestamp()` reads it as local time.
    Naive(NaiveDateTime),
}

impl IsoTime {
    /// `.timestamp()`: a naive time is read as local time.
    pub(crate) fn timestamp(&self) -> Option<f64> {
        let (secs, micros) = match self {
            IsoTime::Aware(dt) => (dt.timestamp(), dt.timestamp_subsec_micros()),
            IsoTime::Naive(n) => {
                let local = Local.from_local_datetime(n).earliest()?;
                (local.timestamp(), local.timestamp_subsec_micros())
            }
        };
        Some(secs as f64 + f64::from(micros) / 1e6)
    }

    fn aware_utc(&self) -> Option<DateTime<Utc>> {
        match self {
            IsoTime::Aware(dt) => Some(dt.with_timezone(&Utc)),
            IsoTime::Naive(_) => None,
        }
    }
}

fn digits(s: &str) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// `datetime.fromisoformat(s)` for the extended forms the APIs and Python
/// itself write: `YYYY-MM-DD`, then any one separator character and
/// `HH[:MM[:SS[.fraction]]]`, then an optional `Z` or `±HH[:MM[:SS]]` /
/// `±HHMM` offset.
pub(crate) fn parse_isoformat(s: &str) -> Option<IsoTime> {
    if !s.is_ascii() || s.len() < 10 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(
        digits(&s[0..4])? as i32,
        digits(&s[5..7])?,
        digits(&s[8..10])?,
    )?;
    if s.len() == 10 {
        return Some(IsoTime::Naive(date.and_time(NaiveTime::MIN)));
    }
    let rest = &s[11..];
    let (time, tz) = match rest.find(['Z', '+', '-']) {
        Some(i) => (&rest[..i], Some(&rest[i..])),
        None => (rest, None),
    };
    let (hms, frac) = match time.find(['.', ',']) {
        Some(i) => (&time[..i], Some(&time[i + 1..])),
        None => (time, None),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.len() != 2) {
        return None;
    }
    let h = digits(parts[0])?;
    let m = parts.get(1).map_or(Some(0), |p| digits(p))?;
    let sec = parts.get(2).map_or(Some(0), |p| digits(p))?;
    let micro = match frac {
        None => 0,
        Some(f) if parts.len() == 3 && !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => {
            let mut f = f.chars().take(6).collect::<String>();
            while f.len() < 6 {
                f.push('0');
            }
            f.parse().ok()?
        }
        Some(_) => return None,
    };
    let naive = date.and_time(NaiveTime::from_hms_micro_opt(h, m, sec, micro)?);
    let Some(tz) = tz else {
        return Some(IsoTime::Naive(naive));
    };
    let offset = if tz == "Z" {
        0
    } else {
        let sign = if tz.starts_with('-') { -1 } else { 1 };
        let body = &tz[1..];
        let (oh, om, os) = if body.contains(':') {
            let p: Vec<&str> = body.split(':').collect();
            if p.len() > 3 || p.iter().any(|x| x.len() != 2) {
                return None;
            }
            (
                digits(p[0])?,
                p.get(1).map_or(Some(0), |x| digits(x))?,
                p.get(2).map_or(Some(0), |x| digits(x))?,
            )
        } else {
            match body.len() {
                2 => (digits(body)?, 0, 0),
                4 => (digits(&body[..2])?, digits(&body[2..])?, 0),
                _ => return None,
            }
        };
        if oh > 23 || om > 59 || os > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60 + os) as i32
    };
    let tz = FixedOffset::east_opt(offset)?;
    tz.from_local_datetime(&naive).single().map(IsoTime::Aware)
}

/// What a Python call raised, for error kinds that are its class name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyError {
    ValueError,
    TypeError,
    AttributeError,
}

impl PyError {
    pub fn name(self) -> &'static str {
        match self {
            PyError::ValueError => "ValueError",
            PyError::TypeError => "TypeError",
            PyError::AttributeError => "AttributeError",
        }
    }
}

// ---------------------------------------------------------------------------
// Credential JSON.

fn parse_object(credentials: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str(credentials) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// The OAuth access token in a credentials JSON string. Only a string token
/// is returned.
pub fn extract_access_token(credentials: &str) -> Option<String> {
    extract_oauth_data(credentials)?
        .get("accessToken")?
        .as_str()
        .map(str::to_owned)
}

/// The `claudeAiOauth` payload of a credentials JSON string.
pub fn extract_oauth_data(credentials: &str) -> Option<Map<String, Value>> {
    match parse_object(credentials)?.remove("claudeAiOauth")? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Stable identity fingerprint for a stored credential.
///
/// Refresh-token hash when one exists (survives access-token rotation, so two
/// generations of the same OAuth lineage compare equal); full-content hash
/// otherwise (API keys and setup-tokens never rotate, so content identity is
/// lineage identity). `None` only for empty input — a caller comparing "did
/// the credential change?" must never get `None` for real bytes, or every
/// comparison against it would degenerate to "changed".
pub fn credential_fingerprint(credentials: &str) -> Option<String> {
    if credentials.is_empty() {
        return None;
    }
    if let Some(Value::String(token)) =
        extract_oauth_data(credentials).and_then(|mut d| d.remove("refreshToken"))
        && !token.is_empty()
    {
        return Some(format!("sha256:{}", sha256_hex(token.as_bytes())));
    }
    Some(format!(
        "sha256-full:{}",
        sha256_hex(credentials.as_bytes())
    ))
}

/// Hash of the access token alone: the part that rotates within a lineage,
/// so a refused token and its replacement compare unequal.
pub fn access_token_fingerprint(credentials: &str) -> Option<String> {
    match extract_oauth_data(credentials)?.remove("accessToken")? {
        Value::String(t) if !t.is_empty() => {
            Some(format!("sha256-at:{}", sha256_hex(t.as_bytes())))
        }
        _ => None,
    }
}

/// The head of a fingerprint that log lines carry: "sha256:" and 12 hex
/// digits, how the usage store's `struckFingerprint` begins.
fn fingerprint_head(credentials: &str) -> String {
    credential_fingerprint(credentials)
        .map(|fp| fp.chars().take(19).collect())
        .unwrap_or_default()
}

/// Raw `refreshTokenExpiresAt` (epoch milliseconds), or `None` when absent or
/// unusable. One reader of the field behind [`login_expires_at_iso`] and
/// [`login_expires_at_epoch`].
fn refresh_token_expires_at_ms(credentials: &str) -> Option<f64> {
    match extract_oauth_data(credentials)?.get("refreshTokenExpiresAt")? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite() && *v > 0.0),
        _ => None,
    }
}

/// When the stored *login* itself lapses, as ISO-8601 UTC, or `None`.
///
/// Claude Code stores `refreshTokenExpiresAt` (epoch milliseconds) next to the
/// access token's `expiresAt`. The two age differently: the access token is
/// renewed from the refresh token on its own, while the refresh token is only
/// ever replaced by a fresh `/login`. Once it lapses the slot reports
/// `relogin_required` and nothing short of logging in again fixes it, so this
/// is the date worth showing *before* that happens. Logins issued before
/// Claude Code recorded the field carry nothing, which means "unknown", never
/// "now".
pub fn login_expires_at_iso(credentials: &str) -> Option<String> {
    let dt = utc_from_ts(refresh_token_expires_at_ms(credentials)? / 1000.0)?;
    Some(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// Epoch-seconds twin of [`login_expires_at_iso`].
pub fn login_expires_at_epoch(credentials: &str) -> Option<f64> {
    refresh_token_expires_at_ms(credentials).map(|v| v / 1000.0)
}

/// Seconds until a stored login must be redone, when that is worth saying.
///
/// `None` means "nothing to say": the stamp is unknown (logins older than the
/// field, API-key slots), the expiry is further out than
/// [`LOGIN_DUE_WITHIN_S`], or the slot is quarantined, whose usage sentinel
/// already reads "re-login needed". Otherwise the seconds left, `0.0` once the
/// stamp is past.
pub fn login_time_left(expires_at: Option<f64>, quarantined: bool, now: f64) -> Option<f64> {
    if quarantined {
        return None;
    }
    let remaining = expires_at? - now;
    if remaining > LOGIN_DUE_WITHIN_S {
        return None;
    }
    Some(remaining.max(0.0))
}

/// `"re-login in 5d 12h"` while a stored login is due (see
/// [`login_time_left`]), `"re-login needed"` once its stamp is past, `None`
/// when there is nothing to say. The countdown is the reset counters'
/// ([`format_countdown`]); `short` keeps its first unit (`"re-login in 5d"`)
/// for rows with little room.
pub fn format_login_expiry(
    expires_at: Option<f64>,
    quarantined: bool,
    now: f64,
    short: bool,
) -> Option<String> {
    let left = login_time_left(expires_at, quarantined, now)?;
    if left <= 0.0 {
        return Some("re-login needed".into());
    }
    let countdown = format_countdown(left);
    let shown = if short {
        countdown.split(' ').next().unwrap_or_default().to_owned()
    } else {
        countdown
    };
    Some(format!("re-login in {shown}"))
}

/// The stamp as the local clock string the reset columns use.
pub fn login_expiry_clock(expires_at: f64, now: f64) -> Option<String> {
    Some(reset_clock_string(
        utc_from_ts(expires_at)?,
        utc_from_ts(now)?,
    ))
}

fn now_ms(now: SystemTime) -> i64 {
    (epoch_secs(now) * 1000.0) as i64
}

/// Whether an OAuth token is expired or about to expire (within
/// [`OAUTH_EXPIRY_BUFFER_MS`]). A non-numeric `expiresAt` is not expired.
pub fn is_oauth_token_expired(expires_at: Option<&Value>, now: SystemTime) -> bool {
    let Some(at) = number_like(expires_at) else {
        return false;
    };
    now_ms(now) + OAUTH_EXPIRY_BUFFER_MS >= at.trunc() as i64
}

/// Whether an OAuth payload is an inference-only setup-token.
///
/// `claude setup-token` issues a long-lived access token with no refresh
/// token and only the `user:inference` scope. The usage endpoint needs
/// `user:profile`, so it never answers such a token: its usage is read from
/// response headers instead (see [`OAuthClient::request_usage_via_probe`]),
/// or not at all.
pub fn is_setup_token(oauth: Option<&Map<String, Value>>) -> bool {
    let Some(oauth) = oauth else { return false };
    if truthy_opt(oauth.get("refreshToken")) {
        return false;
    }
    let Some(Value::Array(scopes)) = oauth.get("scopes") else {
        return false;
    };
    let set: HashSet<Option<&str>> = scopes.iter().map(Value::as_str).collect();
    let want: HashSet<Option<&str>> = SETUP_TOKEN_SCOPES.iter().map(|s| Some(*s)).collect();
    set == want
}

/// A short debug summary of stored OAuth token state.
pub fn build_token_status(credentials: &str, now: SystemTime) -> Option<String> {
    let oauth = extract_oauth_data(credentials).filter(|o| !o.is_empty())?;
    let refresh = if truthy_opt(oauth.get("refreshToken")) {
        "yes"
    } else {
        "no"
    };
    let expires_at = oauth.get("expiresAt");
    let unknown = || Some(format!("oauth: unknown expiry, refresh token {refresh}"));
    let Some(ms) = number_like(expires_at) else {
        return unknown();
    };
    let Some(expires_utc) = utc_from_ts(ms / 1000.0) else {
        return unknown();
    };
    let state = if is_oauth_token_expired(expires_at, now) {
        "expired"
    } else {
        "fresh"
    };
    let now_utc = utc_from_ts(epoch_secs(now))?;
    let (countdown, clock) = format_reset_at(expires_utc, now_utc);
    Some(format!(
        "oauth: {state}, refresh token {refresh}, expires {clock} in {countdown}"
    ))
}

// ---------------------------------------------------------------------------
// Countdown and clock strings.

/// `(countdown, clock)` for a reset time, the clock in local time.
/// `ValueError` for text `fromisoformat` cannot read, `TypeError` for a time
/// without a UTC offset.
pub fn format_reset(resets_at: &str, now: SystemTime) -> Result<(String, String), PyError> {
    let parsed = parse_isoformat(resets_at).ok_or(PyError::ValueError)?;
    let reset = parsed.aware_utc().ok_or(PyError::TypeError)?;
    let now_utc = utc_from_ts(epoch_secs(now)).ok_or(PyError::ValueError)?;
    Ok(format_reset_at(reset, now_utc))
}

/// [`format_reset`] for a JSON value: anything but a string is a `TypeError`.
pub fn format_reset_value(resets_at: &Value, now: SystemTime) -> Result<(String, String), PyError> {
    match resets_at {
        Value::String(s) => format_reset(s, now),
        _ => Err(PyError::TypeError),
    }
}

fn format_reset_at(reset: DateTime<Utc>, now: DateTime<Utc>) -> (String, String) {
    let seconds = (reset - now)
        .num_microseconds()
        .map_or_else(|| (reset - now).num_seconds() as f64, |us| us as f64 / 1e6);
    (format_countdown(seconds), reset_clock_string(reset, now))
}

/// `"5d 12h"` / `"1h 59m"` / `"45m"`: the grammar of every countdown shown.
pub fn format_countdown(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds.trunc() as i64
    } else {
        0
    };
    let (days, rem) = (total / 86400, total % 86400);
    let (hours, rem) = (rem / 3600, rem % 3600);
    let minutes = rem / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// Absolute reset time in local time: "20:39" the same day, else "Jul 5 08:59".
pub fn reset_clock_string(reset: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let reset_local = reset.with_timezone(&Local);
    let now_local = now.with_timezone(&Local);
    if reset_local.date_naive() == now_local.date_naive() {
        reset_local.format("%H:%M").to_string()
    } else {
        format!(
            "{} {} {}",
            reset_local.format("%b"),
            chrono::Datelike::day(&reset_local),
            reset_local.format("%H:%M")
        )
    }
}

/// `(countdown, clock)` for one usage window, or `None` when unknown.
///
/// Recomputed from `resets_at` at render time: the strings cached at fetch
/// time drift as the measurement ages (a countdown frozen 2h ago overstates
/// the remaining wait by those 2h, and a same-day "15:30" clock silently
/// starts meaning yesterday). Entries persisted without `resets_at` fall back
/// to the fetch-time strings — stale beats blank.
pub fn fresh_reset_strings(
    window: &Map<String, Value>,
    now: SystemTime,
) -> Option<(String, String)> {
    if let Some(resets_at) = window.get("resets_at").filter(|v| truthy(v))
        && let Ok(strings) = format_reset_value(resets_at, now)
    {
        return Some(strings);
    }
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let clock = window.get("clock")?;
    let countdown = window.get("countdown").map_or_else(|| "?".to_owned(), text);
    Some((countdown, text(clock)))
}

/// Whether a usage window's recorded reset has come.
///
/// From then on the stored percentage describes a window that has ended, so
/// the human views print no figure for it. Claude Code 2.1.332 applies the
/// same test to the windows it holds: one is kept only while `resets_at` lies
/// ahead. A window whose `resets_at` is missing or unreadable (including one
/// without a UTC offset) has not passed one; [`format_reset`] reads exactly
/// the values this accepts, so a passed window always has a clock to print.
pub fn window_reset_passed(window: Option<&Value>, now: SystemTime) -> bool {
    let Some(Value::String(resets_at)) = window.and_then(|w| w.as_object()?.get("resets_at"))
    else {
        return false;
    };
    let Some(reset) = parse_isoformat(resets_at).and_then(|t| t.aware_utc()) else {
        return false;
    };
    utc_from_ts(epoch_secs(now)).is_some_and(|now| reset <= now)
}

// ---------------------------------------------------------------------------
// Usage readings: normalising and reading them.

/// A reported window that cannot be read as a measurement, or a reply that
/// is not JSON (`bad-response`), or a Python exception class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    Invalid(String),
    Py(PyError),
}

/// The raw `five_hour`/`seven_day` window, or `None` when absent.
///
/// Absent means missing or `null`: from the usage endpoint, a limit the
/// account does not have (a verified Ultra account reports `five_hour:
/// null`); from the header probe, a window it did not carry. `{}` counts as
/// absent too, a compatibility exception for the falsy check this replaces.
/// Any other non-object value is a malformed response.
fn reported_window<'a>(
    data: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>, BuildError> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(w)) => Ok((!w.is_empty()).then_some(w)),
        Some(_) => Err(BuildError::Invalid(format!(
            "{key} must be an object or null"
        ))),
    }
}

/// Normalise one reported window to `{"pct", "resets_at", ...}`.
///
/// `utilization: null` (allowed by Claude Code's usage schema) keeps the
/// window with `pct` null, unavailable rather than zero, and any `resets_at`.
/// A missing, boolean, string, non-finite or negative `utilization` is
/// invalid: dropping the window would let the other one pass as a complete
/// reading.
fn window_entry(
    key: &str,
    window: &Map<String, Value>,
    now: SystemTime,
) -> Result<Value, BuildError> {
    let Some(pct) = window.get("utilization") else {
        return Err(BuildError::Invalid(format!("{key}.utilization is missing")));
    };
    let valid = match pct {
        Value::Null => true,
        Value::Number(n) => n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0),
        _ => false,
    };
    if !valid {
        return Err(BuildError::Invalid(format!(
            "{key}.utilization must be null or a finite non-negative number"
        )));
    }
    let mut entry = Map::new();
    entry.insert("pct".into(), pct.clone());
    if let Some(resets_at) = window.get("resets_at").filter(|v| truthy(v)) {
        let (countdown, clock) = format_reset_value(resets_at, now).map_err(BuildError::Py)?;
        entry.insert("resets_at".into(), resets_at.clone());
        entry.insert("countdown".into(), countdown.into());
        entry.insert("clock".into(), clock.into());
    }
    Ok(Value::Object(entry))
}

/// Normalise raw usage API data into the reading the rest of cswap uses.
///
/// `five_hour`/`seven_day`: an absent window stays absent, `utilization:
/// null` keeps the window with `pct` null, and a malformed one fails the
/// whole fetch as `bad-response` (a refused header probe keeps its rejection
/// instead, see `usage_from_probe`). `extra_usage` becomes `spend`, its
/// credits in cents divided by 100; each `weekly_scoped` entry of `limits`
/// becomes a `scoped` row named by its model. `None` when nothing was
/// reported.
pub fn build_usage_result(data: &Value, now: SystemTime) -> Result<Option<Value>, BuildError> {
    log::debug!(
        "Usage API response: {}",
        serde_json::to_string_pretty(data).unwrap_or_default()
    );
    let Value::Object(data) = data else {
        return Err(BuildError::Py(PyError::AttributeError));
    };
    let mut result = Map::new();
    for key in ["five_hour", "seven_day"] {
        if let Some(window) = reported_window(data, key)? {
            result.insert(key.into(), window_entry(key, window, now)?);
        }
    }

    if let Some(eu) = data.get("extra_usage").filter(|v| truthy(v)) {
        let Value::Object(eu) = eu else {
            return Err(BuildError::Py(PyError::AttributeError));
        };
        if truthy_opt(eu.get("is_enabled")) {
            // Claude Code returns nullable used_credits, monthly_limit and
            // utilization (monthly_limit null = unlimited). All three are
            // needed to render the spend line, so when any is null only the
            // spend entry is skipped.
            let field = |k: &str| eu.get(k).filter(|v| !v.is_null());
            if let (Some(used), Some(limit), Some(util)) = (
                field("used_credits"),
                field("monthly_limit"),
                field("utilization"),
            ) {
                match spend_entry(eu, used, limit, util, now) {
                    Ok(spend) => {
                        result.insert("spend".into(), spend);
                    }
                    Err(e) => log::debug!("extra_usage parse failed: {}", e.name()),
                }
            }
        }
    }

    // Per-model weekly limits live in the newer `limits` array as
    // `weekly_scoped` entries carrying a `scope.model.display_name` (e.g.
    // "Fable"). The five_hour/seven_day keys never expose these.
    if let Some(Value::Array(limits)) = data.get("limits") {
        let mut scoped = Vec::new();
        for lim in limits {
            let Value::Object(lim) = lim else { continue };
            let name = lim
                .get("scope")
                .and_then(Value::as_object)
                .and_then(|s| s.get("model"))
                .and_then(Value::as_object)
                .and_then(|m| m.get("display_name"));
            let (Some(name), Some(pct)) =
                (name.filter(|n| truthy(n)), number_like(lim.get("percent")))
            else {
                continue;
            };
            let mut row = Map::new();
            row.insert("name".into(), name.clone());
            row.insert("pct".into(), json_f64(pct));
            if let Some(resets_at) = lim.get("resets_at").filter(|v| truthy(v)) {
                let (countdown, clock) =
                    format_reset_value(resets_at, now).map_err(BuildError::Py)?;
                row.insert("resets_at".into(), resets_at.clone());
                row.insert("countdown".into(), countdown.into());
                row.insert("clock".into(), clock.into());
            }
            if let Some(Value::String(after)) = lim.get("probe_after") {
                // Only the header probe sets it (see scoped_limit_from_headers).
                row.insert("probe_after".into(), after.clone().into());
            }
            scoped.push(Value::Object(row));
        }
        if !scoped.is_empty() {
            result.insert("scoped".into(), Value::Array(scoped));
        }
    }
    Ok((!result.is_empty()).then_some(Value::Object(result)))
}

fn spend_entry(
    eu: &Map<String, Value>,
    used: &Value,
    limit: &Value,
    util: &Value,
    now: SystemTime,
) -> Result<Value, PyError> {
    let f = |v: &Value| match v {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => {
            py_float(v).ok_or(PyError::ValueError)
        }
        _ => Err(PyError::TypeError),
    };
    let mut spend = Map::new();
    spend.insert("used".into(), json_f64(f(used)? / 100.0));
    spend.insert("limit".into(), json_f64(f(limit)? / 100.0));
    spend.insert("pct".into(), json_f64(f(util)?));
    spend.insert(
        "currency".into(),
        eu.get("currency").cloned().unwrap_or_else(|| "USD".into()),
    );
    if let Some(resets_at) = eu.get("resets_at").filter(|v| truthy(v)) {
        let (countdown, clock) = format_reset_value(resets_at, now)?;
        spend.insert("resets_at".into(), resets_at.clone());
        spend.insert("countdown".into(), countdown.into());
        spend.insert("clock".into(), clock.into());
    }
    Ok(Value::Object(spend))
}

/// One window that gates an account: its label, utilization percentage and
/// reset (the ISO string as fetched, `None` when none was sent).
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub label: String,
    pub pct: f64,
    pub resets_at: Option<String>,
}

impl Window {
    pub fn new(label: &str, pct: f64, resets_at: Option<&str>) -> Self {
        Window {
            label: label.into(),
            pct,
            resets_at: resets_at.map(str::to_owned),
        }
    }
}

fn resets_at_of(window: &Map<String, Value>) -> Option<String> {
    window
        .get("resets_at")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Whether a header-probe reading carries every window a decision needs.
///
/// The 7d window always, plus each configured per-model window; the headers
/// only carry Fable's, and only with `usage.fableProbe` on, so `all` (every
/// per-model window the account has) can never be shown complete. A missing
/// 5h window is not a gap: an Ultra account has none (a 5h header without a
/// usable utilization fails the reading instead, see
/// [`parse_unified_ratelimit_headers`]).
fn header_reading_complete<S: AsRef<str>>(usage: &Map<String, Value>, models: &[S]) -> bool {
    if !matches!(usage.get("seven_day"), Some(Value::Object(_))) {
        return false;
    }
    if models.is_empty() {
        return true;
    }
    let wanted: HashSet<String> = models.iter().map(|m| m.as_ref().to_lowercase()).collect();
    if wanted.contains("all") {
        return false;
    }
    let have: HashSet<String> = match usage.get("scoped") {
        Some(Value::Array(rows)) => rows
            .iter()
            .filter_map(|s| s.get("name")?.as_str().map(str::to_lowercase))
            .collect(),
        _ => HashSet::new(),
    };
    wanted.is_subset(&have)
}

/// Every window that gates this account.
///
/// The reported 5-hour ("5h") and 7-day ("7d") windows: an Ultra account has
/// no 5-hour one, and a window without a figure (`pct` null) is skipped. When
/// `models` is non-empty, each named per-model weekly `scoped` window is
/// included too (matched case-insensitively on display name, e.g. "Fable";
/// the sentinel `all` matches every scoped window the account reports). The
/// single canonical window source for decisions, scheduling and reset math —
/// so a window that binds a decision can never be invisible to the
/// scheduler. `spend` (pay-as-you-go extra-usage credits) is a separate axis
/// and deliberately excluded.
///
/// A header-probe reading (`source: headers`) missing any window the
/// decision needs yields none of its windows, so it reads as unknown — still
/// shown, never ranked: one 5h window at 5% must not pass for 95% headroom.
/// A reading without a 5h window is complete unless a per-model window is
/// needed. A refused probe (`rejected`) adds a 100% `"rejected"` window
/// resetting when the refusal ends, so the account reads as at its limit
/// until then.
pub fn relevant_windows<S: AsRef<str>>(usage: Option<&Value>, models: &[S]) -> Vec<Window> {
    let Some(Value::Object(usage)) = usage else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    let from_headers = usage.get("source").and_then(Value::as_str) == Some(USAGE_SOURCE_HEADERS);
    if !from_headers || header_reading_complete(usage, models) {
        for (key, label) in [("five_hour", FIVE_HOUR_LABEL), ("seven_day", "7d")] {
            if let Some(Value::Object(w)) = usage.get(key)
                && let Some(pct) = number_like(w.get("pct"))
            {
                windows.push(Window {
                    label: label.into(),
                    pct,
                    resets_at: resets_at_of(w),
                });
            }
        }
        if !models.is_empty() {
            let wanted: HashSet<String> =
                models.iter().map(|m| m.as_ref().to_lowercase()).collect();
            let match_all = wanted.contains("all");
            if let Some(Value::Array(scoped)) = usage.get("scoped") {
                for s in scoped {
                    let Value::Object(s) = s else { continue };
                    if let (Some(pct), Some(Value::String(name))) =
                        (number_like(s.get("pct")), s.get("name"))
                        && (match_all || wanted.contains(&name.to_lowercase()))
                    {
                        windows.push(Window {
                            label: name.clone(),
                            pct,
                            resets_at: resets_at_of(s),
                        });
                    }
                }
            }
        }
    }
    if let Some(Value::Object(rejected)) = usage.get("rejected") {
        windows.push(Window {
            label: REJECTED_LABEL.into(),
            pct: 100.0,
            resets_at: resets_at_of(rejected),
        });
    }
    windows
}

/// Remaining percentage before this account hits a rate-limit window.
///
/// The headroom of the *binding* window (`100 - max(pct)`) over
/// [`relevant_windows`]: a model maxed at 100% blocks that model's work even
/// with 5h/7d headroom, so for someone pinned to that model it binds just as
/// hard. `<= 0` means the account is at or over a limit. `None` when usage is
/// unavailable or carries no window data, which callers treat as "unknown"
/// (never auto-skipped).
pub fn account_headroom<S: AsRef<str>>(usage: Option<&Value>, models: &[S]) -> Option<f64> {
    relevant_windows(usage, models)
        .iter()
        .map(|w| w.pct)
        .reduce(f64::max)
        .map(|max| 100.0 - max)
}

// ---------------------------------------------------------------------------
// Rate-limit headers.

fn header_float(headers: &Headers, name: &str) -> Option<f64> {
    py_float_str(headers.get(name)?)
}

/// `(utilization %, resets_at ISO)` of one unified header window, or `None`
/// when its utilization is missing or unusable (a missing reset only drops
/// `resets_at`). A fraction so large its percentage overflows is unusable.
fn unified_window(headers: &Headers, prefix: &str) -> Option<(f64, Option<String>)> {
    let base = format!("anthropic-ratelimit-unified-{prefix}");
    let fraction = header_float(headers, &format!("{base}-utilization"))?;
    if !fraction.is_finite() || fraction < 0.0 {
        return None;
    }
    let pct = (fraction * 100.0 * 100.0).round() / 100.0;
    if !pct.is_finite() {
        return None;
    }
    Some((pct, epoch_header_iso(headers.get(&format!("{base}-reset")))))
}

/// Whether any `anthropic-ratelimit-unified-<prefix>-*` header is sent.
fn unified_window_present(headers: &Headers, prefix: &str) -> bool {
    let start = format!("anthropic-ratelimit-unified-{prefix}-");
    headers
        .names()
        .any(|k| k.to_ascii_lowercase().starts_with(&start))
}

/// An epoch-seconds header value as ISO 8601, or `None` when unusable.
fn epoch_header_iso(raw: Option<&str>) -> Option<String> {
    let ts = py_float_str(raw?)?;
    if ts.is_finite() && ts > 0.0 {
        iso_from_ts(ts)
    } else {
        None
    }
}

/// Map `anthropic-ratelimit-unified-*` response headers to the raw usage API
/// shape, so [`build_usage_result`] normalises them unchanged.
///
/// `-utilization` is a 0-1 fraction (the API's `utilization` is a percentage)
/// and `-reset` is epoch seconds (the API's `resets_at` is ISO 8601). A 5h or
/// 7d window with no header at all is left out; one whose headers are present
/// without a usable utilization is kept with an unreadable utilization so
/// [`build_usage_result`] rejects it. Fable's `7d_oi` bucket becomes a
/// `weekly_scoped` limit named "Fable"; the headers carry no other per-model
/// window and no `extra_usage`. A `rejected` unified status adds a
/// `rejected` entry (see [`OAuthClient::request_usage_via_probe`]).
pub fn parse_unified_ratelimit_headers(headers: &Headers) -> Map<String, Value> {
    let mut data = Map::new();
    for (prefix, key) in UNIFIED_WINDOWS {
        match unified_window(headers, prefix) {
            None => {
                if unified_window_present(headers, prefix) {
                    // Unusable: fail the reading (a string is never a valid figure).
                    data.insert((*key).into(), json!({"utilization": "unusable"}));
                }
            }
            Some((pct, resets_at)) => {
                let mut w = Map::new();
                w.insert("utilization".into(), json_f64(pct));
                if let Some(r) = resets_at {
                    w.insert("resets_at".into(), r.into());
                }
                data.insert((*key).into(), Value::Object(w));
            }
        }
    }
    let limits: Vec<Value> = UNIFIED_SCOPED_WINDOWS
        .iter()
        .filter_map(|(prefix, name, _)| {
            let (pct, resets_at) = unified_window(headers, prefix)?;
            Some(scoped_limit(name, pct, resets_at.as_deref(), None))
        })
        .collect();
    if !limits.is_empty() {
        data.insert("limits".into(), Value::Array(limits));
    }
    if headers.get("anthropic-ratelimit-unified-status") == Some("rejected") {
        let reset = epoch_header_iso(headers.get("anthropic-ratelimit-unified-reset"));
        data.insert("rejected".into(), json!({"resets_at": reset}));
    }
    data
}

/// One per-model weekly limit in the usage API's `limits` shape.
/// `probe_after` is the header probe's own addition, for a bucket it read as
/// spent (see [`scoped_limit_from_headers`]).
fn scoped_limit(name: &str, pct: f64, resets_at: Option<&str>, probe_after: Option<&str>) -> Value {
    let mut limit = Map::new();
    limit.insert("kind".into(), "weekly_scoped".into());
    limit.insert("scope".into(), json!({"model": {"display_name": name}}));
    limit.insert("percent".into(), json_f64(pct));
    if let Some(r) = resets_at.filter(|r| !r.is_empty()) {
        limit.insert("resets_at".into(), r.into());
    }
    if let Some(p) = probe_after.filter(|p| !p.is_empty()) {
        limit.insert("probe_after".into(), p.into());
    }
    Value::Object(limit)
}

/// The per-model bucket a scoped probe's response reports, or `None` when it
/// reports none.
///
/// The bucket is spent when the response's unified status is `rejected` for
/// it, when the bucket's own `-status` is, or when its utilization is at
/// 100%. As Claude Code 2.1.322 reads these headers: a served response whose
/// unified status is `rejected` (with an overage status of `allowed` or
/// `allowed_warning`) ran on usage credits, and a bucket status of
/// `rejected` means "at or past its limit", which alone does not say requests
/// are refused. So whichever way the next request would go, refused or
/// billed to credits, a spent bucket:
///
/// - reads as at least 100%, whatever its utilization header says (a refusal
///   can bind below it, or arrive without one);
/// - resets at the bucket's own reset, else at the unified reset when the
///   unified status is what marked it;
/// - carries `probe_after`, before which no request is sent for it again
///   ([`poll_policy::scoped_probe_after`]). A refusal's Retry-After moves only
///   that deadline: as the row's reset it would end before the bucket does,
///   and a display that rolls a passed weekly reset forward would then show a
///   spent bucket as empty.
///
/// The unified status is for this bucket only when its representative claim
/// names it, or when the response carries no claim. One that names another
/// limit (the 5h window filling after the main probe was served, the usage
/// credits running out) is not this bucket's, which is then read from its
/// own headers alone. The two mistakes are not equal: a bucket wrongly read
/// as spent stays so until `probe_after`, while one wrongly read as having
/// room costs a request that the next poll corrects.
fn scoped_limit_from_headers(
    headers: &Headers,
    prefix: &str,
    retry_after_s: Option<f64>,
    now: f64,
) -> Option<Value> {
    let (_, name, claim) = UNIFIED_SCOPED_WINDOWS
        .iter()
        .find(|(p, _, _)| *p == prefix)
        .expect("a known scoped prefix");
    let base = format!("anthropic-ratelimit-unified-{prefix}");
    let pct = unified_window(headers, prefix).map(|w| w.0);
    let mut resets_at = epoch_header_iso(headers.get(&format!("{base}-reset")));
    let claim_header = headers.get("anthropic-ratelimit-unified-representative-claim");
    let past_limit = headers.get("anthropic-ratelimit-unified-status") == Some("rejected")
        && (claim_header.is_none() || claim_header == Some(claim));
    let spent = past_limit
        || headers.get(&format!("{base}-status")) == Some("rejected")
        || pct.is_some_and(|p| p >= 100.0);
    if !spent {
        return pct.map(|p| scoped_limit(name, p, resets_at.as_deref(), None));
    }
    let retry_after_s = if past_limit { retry_after_s } else { None };
    if past_limit && resets_at.is_none() {
        resets_at = epoch_header_iso(headers.get("anthropic-ratelimit-unified-reset"));
    }
    let until = poll_policy::scoped_probe_after(now, resets_at.as_deref(), retry_after_s);
    Some(scoped_limit(
        name,
        pct.unwrap_or(0.0).max(100.0),
        resets_at.as_deref(),
        iso_from_ts(until).as_deref(),
    ))
}

/// The stored row for bucket `name` as a raw limit while its probe is paused,
/// else `None`. A row whose reset cannot be read is not kept.
fn paused_scoped_limit(last_usage: Option<&Value>, name: &str, now: SystemTime) -> Option<Value> {
    let rows = last_usage?.get("scoped")?.as_array()?;
    for row in rows {
        let Value::Object(r) = row else { continue };
        let Some(pct) = number_like(r.get("pct")) else {
            continue;
        };
        if r.get("name").and_then(Value::as_str) != Some(name)
            || !poll_policy::scoped_probe_paused(r, epoch_secs(now))
        {
            continue;
        }
        let resets_at = r.get("resets_at").filter(|v| truthy(v));
        if let Some(reset) = resets_at
            && format_reset_value(reset, now).is_err()
        {
            return None;
        }
        return Some(scoped_limit(
            name,
            pct,
            resets_at.and_then(Value::as_str),
            r.get("probe_after").and_then(Value::as_str),
        ));
    }
    None
}

// ---------------------------------------------------------------------------
// Outcomes and errors.

/// An account identity: who a token belongs to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub uuid: String,
    pub email: Option<String>,
    #[serde(rename = "organizationUuid")]
    pub organization_uuid: Option<String>,
}

/// Result of a refresh-token grant attempt.
///
/// `credentials` is the full rotated credentials JSON on success. `error`
/// classifies failures so callers can tell a dead refresh-token lineage
/// (permanent: quarantine, stop retrying) from a network blip (transient:
/// retry later):
///
/// - `None` — success (`credentials` is set)
/// - `"invalid_grant"` — the token endpoint rejected the grant; this refresh
///   token is dead and re-login is required
/// - `"invalid_client"` — our client credential was rejected: systemic, no
///   evidence about any slot
/// - `"no_refresh_token"` — the stored credential carries no usable refresh
///   token (also permanent for retry purposes)
/// - `"transient"` — network/server error; the token may still be valid
///
/// The consume gate (switcher) adds kinds of its own.
///
/// `token_account` is the account identity the token endpoint optionally
/// includes alongside a successful grant — a zero-request identity source for
/// the credential just refreshed. `None` when the server omitted it or on
/// failure; callers must treat it as opportunistic.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RefreshOutcome {
    pub credentials: Option<String>,
    pub error: Option<String>,
    pub token_account: Option<Identity>,
    /// Fingerprint of the generation actually consumed (POSTed). Set by the
    /// consume gate, which may substitute a fresher re-read or a session
    /// profile for the caller's snapshot — strike binding must follow the
    /// POSTed bytes, not the snapshot.
    pub consumed_fp: Option<String>,
    /// Did the consumed successor reach the stash? Only meaningful on a
    /// demoted (`transient` WITH credentials) outcome from the consume gate.
    /// False there means both the persist and the stash write failed, so the
    /// successor survives only in `credentials` and retrying POSTs the spent
    /// predecessor. Callers must not promise a stash that never happened.
    pub stashed: bool,
}

impl RefreshOutcome {
    pub fn failed(error: &str) -> Self {
        RefreshOutcome {
            error: Some(error.into()),
            ..Default::default()
        }
    }
}

/// Result of a usage fetch attempt.
///
/// `usage` is the normalised reading on success (it can also be `None` on a
/// successful round trip whose response carried no window data). `error` is
/// `None` on success, else a [`classify_usage_error`] kind (plus
/// `"no-access-token"`, `"setup-token"`, `"refresh-failed"` and the refresh
/// kinds for failures before a request). `retry_after_s` carries the
/// server's Retry-After when sent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageOutcome {
    pub usage: Option<Value>,
    pub error: Option<String>,
    pub retry_after_s: Option<f64>,
    /// Fingerprint of the credential whose refresh token was POSTed when
    /// `error` is a permanent auth kind — lets the store bind the strike to
    /// that generation.
    pub struck_fp: Option<String>,
}

impl UsageOutcome {
    fn ok(usage: Option<Value>) -> Self {
        UsageOutcome {
            usage,
            ..Default::default()
        }
    }

    fn failed(error: impl Into<String>, retry_after_s: Option<f64>) -> Self {
        UsageOutcome {
            error: Some(error.into()),
            retry_after_s,
            ..Default::default()
        }
    }
}

/// Why a usage request (endpoint or probe) produced no reading.
#[derive(Debug, Clone)]
pub enum FetchError {
    /// A reply with a status that is not 2xx.
    Status(Response),
    /// No reply: see [`TransportError::stage`].
    Transport(TransportError),
    /// A body that is not JSON, or a window that is not a measurement.
    BadResponse(String),
    /// A Python exception class, kept as the kind.
    Py(PyError),
}

impl FetchError {
    /// A one-line description for debug logs: never a body.
    fn describe(&self) -> String {
        match self {
            FetchError::Status(r) => format!("<HTTPError {}>", r.status),
            FetchError::Transport(t) => t.to_string(),
            FetchError::BadResponse(m) => format!("bad response: {m}"),
            FetchError::Py(p) => p.name().into(),
        }
    }
}

impl From<BuildError> for FetchError {
    fn from(e: BuildError) -> Self {
        match e {
            BuildError::Invalid(m) => FetchError::BadResponse(m),
            BuildError::Py(p) => FetchError::Py(p),
        }
    }
}

/// The server's `Retry-After` in seconds (the HTTP-date form is rare enough
/// to ignore), clamped at 0.
fn retry_after(headers: &Headers) -> Option<f64> {
    let raw = headers.get("Retry-After").filter(|r| !r.is_empty())?;
    let v = py_float_str(raw)?;
    Some(if v.is_nan() { 0.0 } else { v.max(0.0) })
}

/// Map a usage-fetch failure to `(kind, retry_after_s)`.
///
/// `kind` is a short stable token for logs and backoff decisions:
/// `"http-<code>"`, `"oauth_not_allowed_for_organization"` (a 403 whose body
/// says so), `"timeout"`, `"tls-cert"`, `"network"`, `"bad-response"`, or a
/// Python exception class name. `retry_after_s` is the parsed `Retry-After`
/// when the server sent one.
pub fn classify_usage_error(e: &FetchError) -> (String, Option<f64>) {
    match e {
        FetchError::Status(resp) => {
            let retry = retry_after(&resp.headers);
            if resp.status == 403 {
                // The org-policy 403 (a lapsed plan) names its cause only in
                // the body, so it is the one status whose body is read.
                let code = resp.body.as_ref().ok().and_then(|b| {
                    let head = &b[..b.len().min(4096)];
                    let v: Value = serde_json::from_slice(head).ok()?;
                    v.get("error")?
                        .get("details")?
                        .get("error_code")?
                        .as_str()
                        .map(str::to_owned)
                });
                if code.as_deref() == Some("oauth_not_allowed_for_organization") {
                    return (code.unwrap(), retry);
                }
            }
            (format!("http-{}", resp.status), retry)
        }
        // A certificate the client refused (an untrusted chain, a name that
        // does not match, an expired one) is not an unreachable host: the
        // repair is trust or the clock, so it gets its own kind. Measured on
        // macOS against a local server with truststore 0.10.4: SSL_CERT_FILE
        // adds a CA, and NODE_EXTRA_CA_CERTS, which Claude Code 2.1.322
        // honours, does not. Other TLS failures (a plaintext port) stay
        // "network".
        FetchError::Transport(t) => match t.cause {
            Cause::Timeout => ("timeout".into(), None),
            Cause::TlsCert => ("tls-cert".into(), None),
            Cause::Network => ("network".into(), None),
        },
        FetchError::BadResponse(_) => ("bad-response".into(), None),
        FetchError::Py(p) => (p.name().into(), None),
    }
}

fn retry_after_suffix(retry_after_s: Option<f64>) -> String {
    retry_after_s.map_or_else(String::new, |r| format!(", retry-after {r:.0}s"))
}

/// One WARNING line with the cause, so it lands in the default log file; the
/// detail stays at DEBUG. The line is what users paste into public issues,
/// so `context` must not carry the email, and the server's Retry-After rides
/// along when present.
fn log_usage_failure(context: &str, e: &FetchError, kind: &str, retry_after_s: Option<f64>) {
    let at = if context.is_empty() {
        String::new()
    } else {
        format!(" {context}")
    };
    let mut cause = format!("{kind}{}", retry_after_suffix(retry_after_s));
    if kind == "http-429" {
        // Whether the budget counts per access token or per account depends
        // on the org's 429 regime (both measured; see poll_policy), so the
        // message stays scope-neutral.
        cause.push_str(" (usage-endpoint budget reached; backing off)");
    }
    log::warn!("Usage fetch failed{at}: {cause}");
    log::debug!("Usage fetch failure detail{at}: {}", e.describe());
}

/// A server-controlled header value made safe for one log line: ASCII only (a
/// folded header can carry CR/LF and would forge a line), what an id or a
/// number needs, capped.
fn log_safe(value: Option<&str>) -> String {
    let kept: String = value
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii() && (c.is_ascii_alphanumeric() || " ._:-".contains(*c)))
        .take(64)
        .collect();
    kept.trim().to_owned()
}

/// One INFO line per usage request, success or not, so a block can be traced
/// to the token, slot and process that spent the budget. The token appears
/// only as a 12-hex sha256 prefix of the access token; no email, so the line
/// is paste-safe. No body is read: a 429 adds its Retry-After only.
fn log_usage_request(
    access_token: &str,
    outcome: &str,
    headers: Option<&Headers>,
    slot: Option<&str>,
) {
    let empty = Headers::default();
    let headers = headers.unwrap_or(&empty);
    let tag = &sha256_hex(access_token.as_bytes())[..12];
    let argv0 = std::env::args_os()
        .next()
        .and_then(|a| {
            std::path::Path::new(&a)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| "?".into());
    let at = slot.map_or_else(String::new, |s| format!(" slot {s}"));
    let mut parts = vec![format!(
        "Usage request: {outcome} token {tag}{at} pid {} ({argv0})",
        std::process::id()
    )];
    for name in ["request-id", "x-request-id", "cf-ray"] {
        let value = log_safe(headers.get(name));
        if !value.is_empty() {
            parts.push(format!("{name} {value}"));
        }
    }
    if outcome == "http-429" {
        let value = log_safe(headers.get("Retry-After"));
        if !value.is_empty() {
            parts.push(format!("retry-after {value}"));
        }
    }
    log::info!("{}", parts.join(" "));
}

/// Python's `str()` of an optional float, for log lines shared with it.
fn py_opt_float(v: Option<f64>) -> String {
    v.map_or_else(|| "None".into(), pyjson::float_repr)
}

/// The account identity in a token-endpoint or profile response: a non-empty
/// string `account.uuid` (trimmed) is required, `email`/`organizationUuid`
/// are str-or-None, anything malformed is `None`.
fn parse_identity(data: &Value, email_key: &str) -> Option<Identity> {
    let account = data.get("account")?.as_object()?;
    let uuid = account.get("uuid")?.as_str()?.trim();
    if uuid.is_empty() {
        return None;
    }
    Some(Identity {
        uuid: uuid.into(),
        email: account
            .get(email_key)
            .and_then(Value::as_str)
            .map(str::to_owned),
        organization_uuid: data
            .get("organization")
            .and_then(|o| o.get("uuid"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Call the persist callback, warning loudly on failure: in the log, and on
/// stderr (never stdout, which carries `--json` output).
fn persist(
    env: &Env,
    callback: Option<PersistFn<'_>>,
    account_num: &str,
    email: &str,
    credentials: &str,
) {
    let Some(callback) = callback else { return };
    if let Err(e) = callback(account_num, email, credentials) {
        log::warn!(
            "Refreshed OAuth token for account {account_num} ({email}) but failed to persist it: {e}. \
             The refresh token on disk may now be stale; if the next refresh fails with \
             invalid_grant, re-run `cswap --add-account` after logging in."
        );
        print_warning_stderr(
            &format!(
                "Warning: failed to save refreshed token for account {account_num} ({email}). \
                 If the next refresh fails, re-run `cswap --add-account` after logging in."
            ),
            colors_enabled_for_stdout(env),
        );
    }
}

/// `printer.warning(msg, file=sys.stderr)`: the message in the dark theme's
/// yellow when colours are on.
fn print_warning_stderr(msg: &str, color: bool) {
    if color {
        eprintln!("\x1b[33m{msg}\x1b[0m");
    } else {
        eprintln!("{msg}");
    }
}

/// `printer.colors_enabled()`: `NO_COLOR` off, `FORCE_COLOR` on, else a
/// terminal on stdout that is not `TERM=dumb`.
fn colors_enabled_for_stdout(env: &Env) -> bool {
    if env.var("NO_COLOR").is_some() {
        return false;
    }
    if env.var("FORCE_COLOR").is_some() {
        return true;
    }
    std::io::stdout().is_terminal() && env.var("TERM").is_none_or(|t| t != "dumb")
}

/// Saves a refreshed credential: `(account_num, email, credentials)`.
pub type PersistFn<'a> = &'a dyn Fn(&str, &str, &str) -> crate::Result<()>;
/// Refreshes through the switcher's consume gate: `(account_num, email, snapshot)`.
pub type RefreshFn<'a> = &'a dyn Fn(&str, &str, &str) -> RefreshOutcome;

/// What [`OAuthClient::try_fetch_usage_for_account`] may do beyond a plain fetch.
#[derive(Default, Clone, Copy)]
pub struct FetchOptions<'a> {
    pub persist_credentials: Option<PersistFn<'a>>,
    /// Supersedes the direct refresh POST: the switcher's consume gate, which
    /// re-reads the freshest copy under the slot lock, persists via
    /// fingerprint CAS, and never consumes a superseded snapshot.
    /// `persist_credentials` is then unused for the refresh.
    pub refresh_via: Option<RefreshFn<'a>>,
    /// Read a setup-token account's usage from the header probe.
    pub header_probe: bool,
    /// With the header probe, also probe each per-model bucket (`usage.fableProbe`).
    pub scoped_probe: bool,
    /// The account's stored reading, which may hold a paused per-model row.
    pub last_usage: Option<&'a Value>,
    /// Log a line for each usage endpoint request.
    pub request_log: bool,
}

// ---------------------------------------------------------------------------
// The client.

/// Sends cswap's requests to Anthropic. Production endpoints come from
/// [`OAuthClient::new`]; tests point it at a loopback server.
#[derive(Debug, Clone)]
pub struct OAuthClient {
    env: Env,
    platform_origin: String,
    api_origin: String,
    timeout_cap: Option<Duration>,
}

impl OAuthClient {
    pub fn new(env: &Env) -> Self {
        OAuthClient {
            env: env.clone(),
            platform_origin: PLATFORM_ORIGIN.into(),
            api_origin: API_ORIGIN.into(),
            timeout_cap: None,
        }
    }

    /// Every endpoint at `origin` (a loopback fake server), and no timeout
    /// longer than `timeout_cap`.
    #[cfg(test)]
    pub(crate) fn with_origin(env: &Env, origin: &str, timeout_cap: Option<Duration>) -> Self {
        OAuthClient {
            env: env.clone(),
            platform_origin: origin.into(),
            api_origin: origin.into(),
            timeout_cap,
        }
    }

    fn timeout(&self, t: Duration) -> Duration {
        self.timeout_cap.map_or(t, |cap| cap.min(t))
    }

    fn now(&self) -> SystemTime {
        self.env.clock.now()
    }

    fn send(&self, req: Request) -> Result<Response, TransportError> {
        http::send(&self.env, &req)
    }

    /// Refresh an OAuth access token via a direct token endpoint POST.
    ///
    /// `timeout` bounds the network exchange. Callers that hold locks other
    /// processes contend for pass a budget comfortably inside the
    /// contenders' acquire timeout.
    ///
    /// `no_refresh_token` is a PERMANENT verdict (it strikes at once), so it
    /// demands a structurally complete OAuth object genuinely missing the
    /// field. An unparseable or non-object blob is more likely a torn or
    /// partial read than a real credential shape: transient.
    pub fn try_refresh_oauth_credentials(
        &self,
        credentials: &str,
        timeout: Duration,
    ) -> RefreshOutcome {
        let Some(mut data) = parse_object(credentials) else {
            return RefreshOutcome::failed("transient");
        };
        let mut oauth = match data.get("claudeAiOauth") {
            Some(Value::Object(o)) if truthy_opt(o.get("refreshToken")) => o.clone(),
            _ => return RefreshOutcome::failed("no_refresh_token"),
        };
        let body = pyjson::dumps(&json!({
            "grant_type": "refresh_token",
            "refresh_token": oauth["refreshToken"],
            "client_id": OAUTH_CLIENT_ID,
        }));
        let req = Request::post(
            format!("{}{TOKEN_PATH}", self.platform_origin),
            body.into_bytes(),
            self.timeout(timeout),
        )
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT);

        let resp = match self.send(req) {
            Ok(r) => r,
            Err(t) => {
                match t.stage {
                    // Nothing reached the server, so no grant can have been
                    // spent. The ordinary offline case; it stays quiet.
                    Stage::NotSent => log::debug!("OAuth refresh not sent: {}", t.name),
                    // A timeout or a reset while connecting or writing: the
                    // failure does not say whether the request got through.
                    // INFO, because the default log keeps it and it is not a
                    // reason for alarm.
                    Stage::Sending => log::info!(
                        "OAuth refresh for {} failed while connecting or sending ({}); \
                         whether the request reached the server is unknown.",
                        fingerprint_head(credentials),
                        t.name
                    ),
                    Stage::AwaitingReply => {
                        log::debug!("OAuth refresh failed: {}", t.name);
                        warn_grant_fate_unknown(credentials, &t.name);
                    }
                }
                return RefreshOutcome::failed("transient");
            }
        };

        if !(200..300).contains(&resp.status) {
            return refresh_error_reply(credentials, &resp);
        }

        // The request went out and the reply must be usable: anything else
        // is a reply without a verdict on the grant. The class name only: a
        // decode error's message holds the reply bytes.
        let no_reply = |what: &str| {
            log::debug!("OAuth refresh failed: {what}");
            warn_grant_fate_unknown(credentials, what);
            RefreshOutcome::failed("transient")
        };
        let bytes = match &resp.body {
            Ok(b) => b,
            Err(t) => return no_reply(&t.name),
        };
        let Ok(text) = std::str::from_utf8(bytes) else {
            return no_reply("UnicodeDecodeError");
        };
        let Ok(resp_data) = serde_json::from_str::<Value>(text) else {
            return no_reply("JSONDecodeError");
        };
        let Value::Object(fields) = &resp_data else {
            return no_reply("TypeError");
        };
        let Some(access) = fields.get("access_token") else {
            return no_reply("KeyError");
        };
        let expires_at = match fields.get("expires_in") {
            None => return no_reply("KeyError"),
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => {
                json!(now_ms(self.now()) + n.as_i64().unwrap_or(i64::MAX) * 1000)
            }
            Some(v @ (Value::Number(_) | Value::Bool(_))) => {
                json_f64(now_ms(self.now()) as f64 + number_like(Some(v)).unwrap_or(0.0) * 1000.0)
            }
            Some(_) => return no_reply("TypeError"),
        };
        oauth.insert("accessToken".into(), access.clone());
        oauth.insert("expiresAt".into(), expires_at);
        if let Some(rt) = fields.get("refresh_token").filter(|v| truthy(v)) {
            oauth.insert("refreshToken".into(), rt.clone());
        }
        if let Some(scope) = fields.get("scope").filter(|v| truthy(v)) {
            let Some(scope) = scope.as_str() else {
                return no_reply("AttributeError");
            };
            let scopes: Vec<Value> = scope.split_whitespace().map(Value::from).collect();
            oauth.insert("scopes".into(), Value::Array(scopes));
        }
        data.insert("claudeAiOauth".into(), Value::Object(oauth));
        RefreshOutcome {
            credentials: Some(pyjson::dumps(&Value::Object(data))),
            token_account: parse_identity(&resp_data, "email_address"),
            ..Default::default()
        }
    }

    /// [`Self::try_refresh_oauth_credentials`] with the default timeout,
    /// `None` on any failure.
    pub fn refresh_oauth_credentials(&self, credentials: &str) -> Option<String> {
        self.try_refresh_oauth_credentials(credentials, REFRESH_TIMEOUT)
            .credentials
    }

    /// Resolve an OAuth access token to its account identity, or `None`.
    ///
    /// `GET /api/oauth/profile` answers the one question the credential bytes
    /// can't: *whose* token is this. `None` on any failure — callers treat it
    /// as "unresolvable", never as an error. The identity oracle is strictly
    /// advisory (a switch proceeds without it), so the boundary is strict the
    /// other way: a response counts as resolved only when it carries a
    /// non-empty string `account.uuid` — a schema change that renames it
    /// stays on the fail-open path rather than silently degrading switches.
    /// `email`/`organizationUuid` are optional. Must not be called while any
    /// credential or config lock is held.
    pub fn fetch_oauth_profile(&self, access_token: &str) -> Option<Identity> {
        let req = Request::get(
            format!("{}{PROFILE_PATH}", self.api_origin),
            self.timeout(PROFILE_TIMEOUT),
        )
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT);
        let resp = match self.send(req) {
            Ok(r) => r,
            Err(t) => {
                log::debug!("OAuth profile fetch failed: {t}");
                return None;
            }
        };
        if resp.status == 401 {
            // Evidence, not proof: the live access token can't authenticate.
            // This also fires benignly (family rotated, then the access token
            // expired on an idle machine). Log file only — the caller falls
            // back to pre-fix behavior and the user sees nothing.
            log::warn!(
                "OAuth profile returned 401 while resolving credential ownership; \
                 proceeding without identity (pre-fix behavior)."
            );
            return None;
        }
        if !(200..300).contains(&resp.status) {
            log::debug!("OAuth profile fetch failed: <HTTPError {}>", resp.status);
            return None;
        }
        let data: Value = match resp
            .body
            .map_err(|t| t.name)
            .and_then(|b| serde_json::from_slice(&b).map_err(|_| "JSONDecodeError".into()))
        {
            Ok(v) => v,
            Err(name) => {
                log::debug!("OAuth profile fetch failed: {name}");
                return None;
            }
        };
        if !data.get("account").is_some_and(Value::is_object) {
            log::debug!("OAuth profile response missing account object");
            return None;
        }
        let identity = parse_identity(&data, "email");
        if identity.is_none() {
            log::debug!("OAuth profile response missing account.uuid");
        }
        identity
    }

    /// Request raw utilization data from the usage API.
    ///
    /// `request_log` logs one INFO line for the request (outcome, token tag,
    /// slot, process, request ids); `slot` is the account number it names.
    pub fn request_usage_data(
        &self,
        access_token: &str,
        request_log: bool,
        slot: Option<&str>,
    ) -> Result<Value, FetchError> {
        let req = Request::get(
            format!("{}{USAGE_PATH}", self.api_origin),
            self.timeout(USAGE_TIMEOUT),
        )
        .header("Authorization", format!("Bearer {access_token}"))
        .header("anthropic-beta", OAUTH_BETA_HEADER)
        .header("User-Agent", USER_AGENT);
        let (outcome, headers, result) = match self.send(req) {
            Err(t) => (t.name.clone(), None, Err(FetchError::Transport(t))),
            Ok(resp) if !(200..300).contains(&resp.status) => (
                format!("http-{}", resp.status),
                Some(resp.headers.clone()),
                Err(FetchError::Status(resp)),
            ),
            Ok(resp) => {
                let headers = Some(resp.headers.clone());
                match resp.body {
                    Err(t) => (t.name.clone(), headers, Err(FetchError::Transport(t))),
                    Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                        Ok(v) => ("http-200".into(), headers, Ok(v)),
                        Err(e) => (
                            "JSONDecodeError".into(),
                            headers,
                            Err(FetchError::BadResponse(format!(
                                "not JSON ({:?})",
                                e.classify()
                            ))),
                        ),
                    },
                }
            }
        };
        if request_log {
            log_usage_request(access_token, &outcome, headers.as_ref(), slot);
        }
        result
    }

    /// Fetch 5-hour and 7-day utilization from the usage API; `None` on any failure.
    pub fn fetch_usage(&self, access_token: &str) -> Option<Value> {
        match self.fetch_and_build(access_token, false, None) {
            Ok(usage) => usage,
            Err(e) => {
                let (kind, _) = classify_usage_error(&e);
                log_usage_failure("", &e, &kind, None);
                None
            }
        }
    }

    fn fetch_and_build(
        &self,
        access_token: &str,
        request_log: bool,
        slot: Option<&str>,
    ) -> Result<Option<Value>, FetchError> {
        let data = self.request_usage_data(access_token, request_log, slot)?;
        Ok(build_usage_result(&data, self.now())?)
    }

    fn probe(&self, access_token: &str, model: &str) -> Result<Response, TransportError> {
        let body = pyjson::dumps(&json!({
            "model": model,
            "max_tokens": 1,
            "system": USAGE_PROBE_SYSTEM,
            "messages": [{"role": "user", "content": "hi"}],
        }));
        let req = Request::post(
            format!("{}{PROBE_PATH}", self.api_origin),
            body.into_bytes(),
            self.timeout(PROBE_TIMEOUT),
        )
        .header("Authorization", format!("Bearer {access_token}"))
        .header("anthropic-beta", OAUTH_BETA_HEADER)
        .header("anthropic-version", USAGE_PROBE_API_VERSION)
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT);
        self.send(req)
    }

    /// Read utilization from the rate-limit headers of a minimal model request.
    ///
    /// Every `/v1/messages` response carries the account's unified 5h/7d
    /// utilization, and inference is the one thing a setup-token may do. The
    /// request asks for a single Haiku output token. Returns the raw usage
    /// API shape (possibly empty) from [`parse_unified_ratelimit_headers`].
    /// Per-model weekly buckets (Fable's) are not in it: they are only
    /// reported on that model's own responses.
    ///
    /// A 429 carrying `anthropic-ratelimit-unified-status: rejected` is the
    /// account confirming its quota refuses inference, whatever the
    /// utilization numbers say (a per-model or overage limit can bind below
    /// 100% on 5h/7d), so it is returned as a reading with a `rejected`
    /// entry rather than an error: `{"resets_at": when the refusal ends —
    /// now + Retry-After, else the unified reset header, else null,
    /// "retry_after_s": Retry-After or null}`. A bare 429 (no rejected
    /// status) proves no exhaustion and stays an `http-429` failure with its
    /// Retry-After.
    pub fn request_usage_via_probe(
        &self,
        access_token: &str,
    ) -> Result<Map<String, Value>, FetchError> {
        let resp = self
            .probe(access_token, USAGE_PROBE_MODEL)
            .map_err(FetchError::Transport)?;
        if (200..300).contains(&resp.status) {
            return Ok(parse_unified_ratelimit_headers(&resp.headers));
        }
        let mut data = parse_unified_ratelimit_headers(&resp.headers);
        if resp.status != 429 || !data.contains_key("rejected") {
            return Err(FetchError::Status(resp));
        }
        let (_, retry) = classify_usage_error(&FetchError::Status(resp));
        let Some(Value::Object(rejected)) = data.get_mut("rejected") else {
            unreachable!("checked above")
        };
        if let Some(r) = retry {
            let until = iso_from_ts(epoch_secs(self.now()) + r);
            rejected.insert("resets_at".into(), until.map_or(Value::Null, Value::from));
        }
        rejected.insert("retry_after_s".into(), retry.map_or(Value::Null, json_f64));
        Ok(data)
    }

    /// Add to `data` each per-model weekly bucket the main probe lacks.
    ///
    /// The unified headers report such a bucket (Fable's) only on that
    /// model's own responses, so each of [`USAGE_PROBE_SCOPED_MODELS`] costs
    /// one more 1-token request per poll. Only the per-model `limits` are
    /// taken from it: the 5h/7d windows and any account-level rejection stay
    /// the main probe's, since one model's limit refusing says nothing about
    /// the others.
    ///
    /// No request is sent for a bucket:
    ///
    /// - the main response already carries;
    /// - whose row in `last_usage` (the stored reading) is still paused
    ///   ([`poll_policy::scoped_probe_paused`]): it was read as spent, and
    ///   that row is carried into this reading as it is;
    /// - when the main probe says `rejected`, refused or served: the account
    ///   is past a limit of its own, and a second request only adds load or
    ///   spends usage credits.
    fn add_scoped_limits(
        &self,
        data: &mut Map<String, Value>,
        access_token: &str,
        last_usage: Option<&Value>,
    ) {
        let mut limits: Vec<Value> = match data.get("limits") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        let mut have: HashSet<String> = limits
            .iter()
            .filter_map(|l| {
                l.get("scope")?
                    .get("model")?
                    .get("display_name")?
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        let now = self.now();
        for (model, prefix) in USAGE_PROBE_SCOPED_MODELS {
            let (_, name, _) = UNIFIED_SCOPED_WINDOWS
                .iter()
                .find(|(p, _, _)| p == prefix)
                .expect("every probed model has a scoped window");
            if have.contains(*name) {
                continue;
            }
            let mut limit = paused_scoped_limit(last_usage, name, now);
            if let Some(l) = &limit {
                log::debug!(
                    "Scoped usage probe ({model}) paused until {}: keeping the stored row",
                    l.get("probe_after")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                );
            } else if !data.contains_key("rejected") {
                limit = self.probe_scoped_limit(access_token, model, prefix, now);
            }
            if let Some(l) = limit {
                have.insert((*name).into());
                limits.push(l);
            }
        }
        if !limits.is_empty() {
            data.insert("limits".into(), Value::Array(limits));
        }
    }

    /// One 1-token request to `model`, read as its weekly bucket.
    ///
    /// A served response, and a 429 with `anthropic-ratelimit-unified-status:
    /// rejected`, both describe the bucket. Anything else (a bare 429, no
    /// access to the model, a network error) says nothing about it: `None`.
    fn probe_scoped_limit(
        &self,
        access_token: &str,
        model: &str,
        prefix: &str,
        now: SystemTime,
    ) -> Option<Value> {
        let now = epoch_secs(now);
        match self.probe(access_token, model) {
            Ok(resp) if (200..300).contains(&resp.status) => {
                scoped_limit_from_headers(&resp.headers, prefix, None, now)
            }
            Ok(resp) => {
                let refused = resp.status == 429
                    && resp.headers.get("anthropic-ratelimit-unified-status") == Some("rejected");
                if !refused {
                    log::debug!("Scoped usage probe ({model}) failed: HTTP {}", resp.status);
                    return None;
                }
                let retry = retry_after(&resp.headers);
                scoped_limit_from_headers(&resp.headers, prefix, retry, now)
            }
            Err(t) => {
                log::debug!("Scoped usage probe ({model}) failed: {t}");
                None
            }
        }
    }

    /// Usage from the header probe, classified like an endpoint fetch.
    ///
    /// `scoped_probe` (`usage.fableProbe`) adds the per-model weekly buckets,
    /// each from a request of its own unless `last_usage`, the account's
    /// stored reading, shows that bucket as spent.
    ///
    /// The result is marked `source: headers` and keeps the probe's
    /// `rejected` entry, so a refused probe is stored (and decided on) as an
    /// account at its limit until the refusal ends, never as a healthy
    /// reading. That rejection outranks a window that fails to normalise:
    /// instead of failing as `bad-response`, the reading then keeps
    /// `rejected` and drops the account's windows, readable ones included.
    /// Per-model rows are not among those and stay.
    fn usage_from_probe(
        &self,
        access_token: &str,
        context: &str,
        scoped_probe: bool,
        last_usage: Option<&Value>,
    ) -> UsageOutcome {
        let data = match self.request_usage_via_probe(access_token) {
            Ok(mut data) => {
                if scoped_probe {
                    self.add_scoped_limits(&mut data, access_token, last_usage);
                }
                data
            }
            Err(e) => {
                let (kind, retry) = classify_usage_error(&e);
                log::warn!(
                    "Usage header probe failed {context}: {kind}{}",
                    retry_after_suffix(retry)
                );
                log::debug!(
                    "Usage header probe failure detail {context}: {}",
                    e.describe()
                );
                return UsageOutcome::failed(kind, retry);
            }
        };
        self.usage_from_probe_data(data, context)
    }

    fn usage_from_probe_data(&self, data: Map<String, Value>, context: &str) -> UsageOutcome {
        let now = self.now();
        let data_value = Value::Object(data);
        let mut usage = match build_usage_result(&data_value, now) {
            Ok(u) => u.unwrap_or_else(|| json!({})),
            Err(e) => {
                let fetch_error = FetchError::from(e.clone());
                let (kind, _) = classify_usage_error(&fetch_error);
                log::debug!(
                    "Usage header probe failure detail {context}: {}",
                    fetch_error.describe()
                );
                if !(matches!(e, BuildError::Invalid(_)) && data_value.get("rejected").is_some()) {
                    log::warn!("Usage header probe failed {context}: {kind}");
                    return UsageOutcome::failed(kind, None);
                }
                // A rejection outranks its unreadable windows: the refusal
                // and its Retry-After are kept, so the account stays at its
                // limit. So are the per-model rows: a paused one dropped here
                // would be asked about again as soon as the refusal ends.
                log::warn!("Usage header probe {context}: {kind}, keeping the rejection");
                let limits = data_value.get("limits").cloned().unwrap_or(Value::Null);
                match build_usage_result(&json!({"limits": limits}), now) {
                    Ok(u) => u.unwrap_or_else(|| json!({})),
                    Err(e) => {
                        let (kind, _) = classify_usage_error(&FetchError::from(e));
                        log::warn!("Usage header probe failed {context}: {kind}");
                        return UsageOutcome::failed(kind, None);
                    }
                }
            }
        };
        let usage_map = usage.as_object_mut().expect("a reading is an object");
        if let Some(rejected) = data_value.get("rejected") {
            usage_map.insert("rejected".into(), rejected.clone());
            log::warn!(
                "Usage header probe {context}: request rejected (retry-after {})",
                py_opt_float(rejected.get("retry_after_s").and_then(Value::as_f64))
            );
        }
        if usage_map.is_empty() {
            log::warn!("Usage header probe {context}: response carried no rate-limit headers");
            return UsageOutcome::failed("bad-response", None);
        }
        usage_map.insert("source".into(), USAGE_SOURCE_HEADERS.into());
        UsageOutcome::ok(Some(usage))
    }

    fn refresh(
        &self,
        opts: &FetchOptions<'_>,
        account_num: &str,
        email: &str,
        credentials: &str,
    ) -> RefreshOutcome {
        match opts.refresh_via {
            Some(via) => via(account_num, email, credentials),
            None => self.try_refresh_oauth_credentials(credentials, REFRESH_TIMEOUT),
        }
    }

    /// Fetch usage for an account, refreshing expired tokens for inactive
    /// accounts only.
    ///
    /// Active accounts are never refreshed — Claude Code owns those
    /// credentials and coordinates its own refresh through a lock cswap does
    /// not hold here. An inactive account whose token is expired is refreshed
    /// first, and one whose request gets a 401 is refreshed and retried once.
    ///
    /// A setup-token credential (see [`is_setup_token`]) never reaches the
    /// usage endpoint, which cannot answer its inference-only scope. With
    /// `header_probe` its usage comes from
    /// [`Self::request_usage_via_probe`] instead, in place of the endpoint
    /// request, so the caller's poll plan and backoff pace it exactly like an
    /// endpoint fetch; without it the outcome is the `"setup-token"` error
    /// and no request is sent.
    pub fn try_fetch_usage_for_account(
        &self,
        account_num: &str,
        email: &str,
        credentials: &str,
        is_active: bool,
        opts: FetchOptions<'_>,
    ) -> UsageOutcome {
        let context = format!("for account {account_num}"); // no email: paste-safe
        let mut oauth = extract_oauth_data(credentials);
        let Some(mut access_token) = oauth
            .as_ref()
            .and_then(|o| o.get("accessToken"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
        else {
            return UsageOutcome::failed("no-access-token", None);
        };

        if is_setup_token(oauth.as_ref()) {
            if opts.header_probe {
                return self.usage_from_probe(
                    &access_token,
                    &context,
                    opts.scoped_probe,
                    opts.last_usage,
                );
            }
            return UsageOutcome::failed("setup-token", None);
        }

        let mut working = credentials.to_owned();
        let has_refresh = |o: &Option<Map<String, Value>>| {
            o.as_ref()
                .is_some_and(|o| truthy_opt(o.get("refreshToken")))
        };

        if !is_active
            && has_refresh(&oauth)
            && is_oauth_token_expired(oauth.as_ref().and_then(|o| o.get("expiresAt")), self.now())
        {
            let refresh = self.refresh(&opts, account_num, email, &working);
            if let Some(fresh) = refresh.credentials {
                working = fresh;
                if opts.refresh_via.is_none() {
                    persist(
                        &self.env,
                        opts.persist_credentials,
                        account_num,
                        email,
                        &working,
                    );
                }
                if let Some(new_oauth) = extract_oauth_data(&working).filter(|o| !o.is_empty()) {
                    if let Some(t) = new_oauth
                        .get("accessToken")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        access_token = t.to_owned();
                    }
                    oauth = Some(new_oauth);
                }
            } else if let Some(err) = refresh.error.as_deref() {
                if err == "invalid_grant" || err == "no_refresh_token" {
                    // The lineage is server-rejected (or structurally
                    // absent) — permanently dead. The expired token would
                    // only add a 401/429 to a lost cause: report the
                    // permanent failure so the store can quarantine. The
                    // strike binds to the bytes the gate actually POSTed.
                    return UsageOutcome {
                        error: Some(err.into()),
                        struck_fp: refresh
                            .consumed_fp
                            .or_else(|| credential_fingerprint(&working)),
                        ..Default::default()
                    };
                }
                if DETERMINISTIC_REFRESH_ERRORS.contains(&err) {
                    // Hitting the usage endpoint with the known-expired token
                    // would 401 every pass: surface the distinct kind, whose
                    // note names the remedy.
                    return UsageOutcome::failed(err, None);
                }
            }
            // A transient refresh failure falls through to try the expired
            // token; the 401 path below retries the refresh.
        }

        let first = self.fetch_and_build(&access_token, opts.request_log, Some(account_num));
        let e = match first {
            Ok(usage) => return UsageOutcome::ok(usage),
            Err(e) => e,
        };
        let (kind, retry) = classify_usage_error(&e);
        let is_401 = matches!(&e, FetchError::Status(r) if r.status == 401);
        if !is_401 || is_active || !has_refresh(&oauth) {
            log_usage_failure(&context, &e, &kind, retry);
            return UsageOutcome::failed(kind, retry);
        }

        // Retry once after refreshing on 401 (inactive accounts only). A
        // server-rejected grant means this lineage is permanently dead —
        // surfaced distinctly so the store can quarantine instead of
        // retrying a dead token forever.
        let refresh = self.refresh(&opts, account_num, email, &working);
        let Some(fresh) = refresh.credentials else {
            log_usage_failure(&context, &e, &kind, None);
            let err = refresh.error.as_deref().unwrap_or_default();
            let dead = err == "invalid_grant" || err == "no_refresh_token";
            // Deterministic kinds keep their identity here too: collapsing
            // them to "refresh-failed" would hide their remedy exactly on the
            // 401 path (a not-yet-locally-expired token the server already
            // rotated past).
            let distinct = dead || DETERMINISTIC_REFRESH_ERRORS.contains(&err);
            return UsageOutcome {
                error: Some(if distinct {
                    err.into()
                } else {
                    "refresh-failed".into()
                }),
                struck_fp: if dead {
                    refresh
                        .consumed_fp
                        .or_else(|| credential_fingerprint(&working))
                } else {
                    None
                },
                ..Default::default()
            };
        };
        working = fresh;
        if opts.refresh_via.is_none() {
            persist(
                &self.env,
                opts.persist_credentials,
                account_num,
                email,
                &working,
            );
        }
        let Some(new_token) = extract_oauth_data(&working)
            .and_then(|o| {
                o.get("accessToken")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|t| !t.is_empty())
        else {
            return UsageOutcome::failed("refresh-failed", None);
        };
        match self.fetch_and_build(&new_token, opts.request_log, Some(account_num)) {
            Ok(usage) => UsageOutcome::ok(usage),
            Err(e) => {
                let (kind, retry) = classify_usage_error(&e);
                log_usage_failure(&format!("{context} after refresh"), &e, &kind, retry);
                UsageOutcome::failed(kind, retry)
            }
        }
    }

    /// The usage reading or `None` (see [`Self::try_fetch_usage_for_account`]
    /// for the cause).
    pub fn fetch_usage_for_account(
        &self,
        account_num: &str,
        email: &str,
        credentials: &str,
        is_active: bool,
        persist_credentials: Option<PersistFn<'_>>,
    ) -> Option<Value> {
        self.try_fetch_usage_for_account(
            account_num,
            email,
            credentials,
            is_active,
            FetchOptions {
                persist_credentials,
                ..Default::default()
            },
        )
        .usage
    }
}

/// The token endpoint answered with an error status.
///
/// Permanent only when the server itself rejected the grant: a 400/401/403
/// AND the RFC 6749 section 5.2 verdict as the top-level `error` member of
/// its JSON body. A substring scan would misclassify (the marker can appear
/// inside another envelope's detail text), and a dead-token verdict
/// quarantines the slot on the spot. Anything ambiguous stays transient: a
/// misclassified transient costs one retry, a misclassified permanent
/// wrongly quarantines a live token.
fn refresh_error_reply(credentials: &str, resp: &Response) -> RefreshOutcome {
    // Reading the error body can fail too, when a gateway drops the
    // connection part-way. That is a reply without a verdict.
    let (body, unread) = match &resp.body {
        Ok(b) => (String::from_utf8_lossy(b).into_owned(), String::new()),
        Err(t) => (String::new(), format!(", body unread ({})", t.name)),
    };
    let err: Option<Value> = if matches!(resp.status, 400 | 401 | 403) {
        serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.as_object()?.get("error").cloned())
    } else {
        None
    };
    let err_str = err.as_ref().and_then(Value::as_str);
    // The status and a known OAuth error code only: the body is whatever a
    // server or a proxy chose to send.
    let known = err_str.filter(|e| OAUTH_ERROR_CODES.contains(e));
    log::debug!(
        "OAuth refresh failed: HTTP {}, error {}{unread}",
        resp.status,
        known.unwrap_or("unrecognised")
    );
    // invalid_grant: this slot's refresh lineage is dead. invalid_client: OUR
    // client credential was rejected — systemic, no evidence about any slot,
    // so it keeps its own kind and lands no strike.
    if let Some(e @ ("invalid_grant" | "invalid_client")) = err_str {
        return RefreshOutcome::failed(e);
    }
    if resp.status >= 500 {
        // Not a verdict on the grant either: a gateway can report an error
        // for a request the origin already acted on.
        warn_grant_fate_unknown(credentials, &format!("HTTP {}", resp.status));
    }
    RefreshOutcome::failed("transient")
}

/// Log a refresh that went out and came back without a verdict on the grant.
///
/// The outcome stays `transient`: a retry is the only move either way. But a
/// timeout, a reset or a server error is not proof that nothing was spent,
/// and if the server did rotate the grant, the next refresh of these same
/// bytes gets invalid_grant. WARNING is a level the default log keeps, so
/// that later strike can be traced back to this exchange. The line carries
/// the head of the credential fingerprint, the value the usage store writes
/// as `struckFingerprint`; `what` is a status or an error class, never reply
/// text, which can hold tokens.
fn warn_grant_fate_unknown(credentials: &str, what: &str) {
    log::warn!(
        "OAuth refresh for {} got no usable reply ({what}). The refresh token on disk may now \
         be spent; if the next refresh fails with invalid_grant, re-run `cswap --add-account` \
         after logging in.",
        fingerprint_head(credentials)
    );
}

#[cfg(test)]
mod tests;
