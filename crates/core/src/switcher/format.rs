//! Human rendering of an account's usage, plan and token state, shared by
//! `cswap list`, `status` and the interactive views. Ports the module-level
//! helpers of `switcher.py`.

use std::path::Path;
use std::time::SystemTime;

use serde_json::{Map, Value};

use crate::credentials::services::resolve_lenient;
use crate::json_output::{
    USAGE_API_KEY, USAGE_FOREIGN_CREDENTIAL, USAGE_KEYCHAIN_UNAVAILABLE, USAGE_RELOGIN_REQUIRED,
    USAGE_TOKEN_EXPIRED,
};
use crate::printer::{Printer, format_age};
use crate::usage_store::UsageEntry;
use crate::{Env, oauth, pace, poll_policy, subscription};

/// Show a "· Xm ago" age note on displayed usage older than this. Inside the
/// serve TTL the data is current by design (that is the polling cadence), so
/// an age note there would be permanent noise.
pub const USAGE_AGE_NOTE_S: f64 = poll_policy::SERVE_TTL_S;

/// Domain of the placeholder address `add_account_from_token` gives a token
/// that carries no account of its own.
pub const TOKEN_PLACEHOLDER_DOMAIN: &str = "@token.local";

/// Stash reasons that mean the slot was NOT freshened, so reporting no error
/// would lie to the caller. A REMOVED slot has nothing left to activate, and a
/// CAS CONFLICT left the slot holding a racing writer's newer lineage
/// (freshened); both are excluded. An UNREADABLE store is neither: the CAS
/// could not be evaluated, so the slot may still hold the spent generation.
pub const DEMOTING_STASH_REASONS: &[&str] = &[
    "consume-gate-persist-failed",
    "consume-gate-persist-lock-failed",
    "consume-gate-unpersisted",
    "consume-gate-store-unreadable",
];

/// Friendly text for usage error kinds that deserve an explanation beyond
/// their identifier (the "usage unavailable (…)" detail).
pub const ERROR_NOTES: &[(&str, &str)] = &[
    (
        "store-unmirrored",
        "CLAUDE_SECURESTORAGE_CONFIG_DIR set — unset it or run from a normal shell",
    ),
    (
        "invalid_client",
        "cswap's OAuth client was rejected — systemic, not this account",
    ),
    (
        "consume-busy",
        "another cswap surface holds the slot — retries next pass",
    ),
    (
        "stash-unreadable",
        "this slot's stashed successor is unreadable — unlock the keychain or fix the \
         file, then retry; `cswap unclaimed` inspects it",
    ),
    (
        "live-login",
        "the live login is this account's, so Claude Code renews it — switch to this \
         account to realign",
    ),
    (
        "oauth_not_allowed_for_organization",
        "this account's organization does not allow OAuth sign-in (a lapsed plan or an \
         org policy), so its usage cannot be read — renewing the plan restores it",
    ),
    (
        "tls-cert",
        "the TLS certificate was refused — if a proxy re-signs traffic, trust its CA in \
         the OS certificate store or via SSL_CERT_FILE (NODE_EXTRA_CA_CERTS is not read); \
         otherwise check for a captive portal or a wrong system clock",
    ),
    (
        "setup-token",
        "setup-tokens cannot read the usage endpoint — `cswap config set \
         usage.headerProbe true` reads it from a 1-token request",
    ),
];

/// Human notes for sentinel usage states. Public: the TUI renders the same
/// wording, so both surfaces describe a state identically.
pub const SENTINEL_NOTES: &[(&str, &str)] = &[
    (
        USAGE_TOKEN_EXPIRED,
        "token expired — refresh deferred this pass; retries automatically",
    ),
    (
        USAGE_FOREIGN_CREDENTIAL,
        "live credential belongs to another account — a switch repairs it",
    ),
    (USAGE_API_KEY, "API key (no quota)"),
    (
        USAGE_KEYCHAIN_UNAVAILABLE,
        "keychain unavailable — locked or in use; try again",
    ),
    (
        USAGE_RELOGIN_REQUIRED,
        "re-login needed — refresh token dead; run: cswap login",
    ),
];

fn lookup<'a>(table: &'a [(&str, &'a str)], key: &str) -> Option<&'a str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// The friendly note for a usage error kind, else the kind itself.
pub fn error_note(kind: &str) -> &str {
    lookup(ERROR_NOTES, kind).unwrap_or(kind)
}

/// The note shown under an account in a sentinel state.
///
/// The re-login note ends in the command that repairs it; with the account's
/// number it pre-fills the account's address on the sign-in page.
pub fn sentinel_note(sentinel: &str, account_num: Option<&str>) -> String {
    let note = lookup(SENTINEL_NOTES, sentinel).unwrap_or(sentinel);
    match account_num {
        Some(num) if sentinel == USAGE_RELOGIN_REQUIRED => format!("{note} {num}"),
        _ => note.to_owned(),
    }
}

/// "last seen 53% used · 12m ago" from an entry's last-good measurement.
/// Public: the TUI renders the same note under sentinel states.
pub fn last_seen_note(env: &Env, entry: &UsageEntry) -> Option<String> {
    let fetched_at = entry.fetched_at?;
    let headroom = oauth::account_headroom::<&str>(entry.last_good.as_ref(), &[])?;
    Some(format!(
        "last seen {:.0}% used · {}",
        100.0 - headroom,
        format_age(env, (fetched_at * 1000.0) as i64)
    ))
}

/// `"  (ahead of pace)"` when a weekly window is meaningfully ahead of pace.
pub fn pace_marker(window: &Value, fetched_at: Option<f64>) -> &'static str {
    match pace::compute_pace(Some(window), fetched_at) {
        Some(r) if r.ahead => "  (ahead of pace)",
        _ => "",
    }
}

/// A number as Python's `f"{x:>3.0f}"`.
fn pct3(x: f64) -> String {
    format!("{x:>3.0}")
}

/// `f"{x:,.2f}"`: two decimals with thousands separators.
fn money(x: f64) -> String {
    let text = format!("{:.2}", x.abs());
    let (int, frac) = text.split_once('.').unwrap_or((&text, "00"));
    let mut grouped = String::new();
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let sign = if x.is_sign_negative() && x != 0.0 {
        "-"
    } else {
        ""
    };
    format!("{sign}{grouped}.{frac}")
}

/// A window's `pct` as Python's `isinstance(x, (int, float))` sees it.
fn pct_of(w: &Map<String, Value>) -> Option<f64> {
    match w.get("pct")? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

fn num(w: &Map<String, Value>, key: &str) -> f64 {
    w.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// The row body for a window whose reset has passed: when it ended, with no
/// figure and no marker (the stored ones describe the window that ended),
/// laid out like a current row so the clocks share a column:
///
/// ```text
/// ├ 5h:    ?   reset  Nov 26 03:20
/// └ 7d:  22%   resets Nov 30 22:20  in 2d 23h
/// ```
fn passed_reset_body(window: &Map<String, Value>, now: SystemTime) -> String {
    let clock = oauth::fresh_reset_strings(window, now)
        .map(|(_, clock)| clock)
        .unwrap_or_default();
    format!("   ?   {:<6} {clock}", "reset")
}

/// `(label, body)` rows for one usage measurement, unpadded.
pub fn usage_rows(
    usage: &Map<String, Value>,
    fetched_at: Option<f64>,
    now: SystemTime,
) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    if let Some(spend) = usage
        .get("spend")
        .and_then(Value::as_object)
        .filter(|s| !s.is_empty())
    {
        let (used, limit, pct) = (num(spend, "used"), num(spend, "limit"), num(spend, "pct"));
        let money_part = format!("${} / ${}", money(used), money(limit));
        let body = match oauth::fresh_reset_strings(spend, now) {
            Some((_, clock)) => format!("{}%   resets {clock:<12}  {money_part}", pct3(pct)),
            None => format!("{}%   {money_part}", pct3(pct)),
        };
        rows.push(("$$".to_owned(), body));
    }
    for (label, key) in [("5h", "five_hour"), ("7d", "seven_day")] {
        let Some(w) = usage
            .get(key)
            .and_then(Value::as_object)
            .filter(|w| !w.is_empty())
        else {
            continue;
        };
        let wv = Value::Object(w.clone());
        if oauth::window_reset_passed(Some(&wv), now) {
            rows.push((label.to_owned(), passed_reset_body(w, now)));
            continue;
        }
        // Pace applies to the weekly window only, never 5h (issue #125).
        let marker = if label == "7d" {
            pace_marker(&wv, fetched_at)
        } else {
            ""
        };
        // A pct of None (utilization unavailable) renders as `?`, never 0%.
        let pct = pct_of(w).map_or_else(|| "   ?".to_owned(), |p| format!("{}%", pct3(p)));
        let body = match oauth::fresh_reset_strings(w, now) {
            Some((countdown, clock)) => {
                format!("{pct}   resets {clock:<12}  in {countdown}{marker}")
            }
            None => format!("{pct}{marker}"),
        };
        rows.push((label.to_owned(), body));
    }
    for w in usage
        .get("scoped")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        let name = w
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let wv = Value::Object(w.clone());
        if oauth::window_reset_passed(Some(&wv), now) {
            rows.push((name, passed_reset_body(w, now)));
            continue;
        }
        // Per-model weekly limits (e.g. Fable): flag one at or over its limit,
        // the usual reason to switch.
        let pct = pct_of(w).unwrap_or(0.0);
        let marker = if pct >= 100.0 {
            "  (!)"
        } else {
            pace_marker(&wv, fetched_at)
        };
        let body = match oauth::fresh_reset_strings(w, now) {
            Some((countdown, clock)) => format!(
                "{}%   resets {clock:<12}  in {countdown}{marker}",
                pct3(pct)
            ),
            None => format!("{}%{marker}", pct3(pct)),
        };
        rows.push((name, body));
    }
    if let Some(rejected) = usage.get("rejected").and_then(Value::as_object) {
        // A refused header probe (setup-tokens): at its limit until it ends.
        let body = match oauth::fresh_reset_strings(rejected, now) {
            Some((countdown, clock)) => format!("rejected   until {clock:<12}  in {countdown}"),
            None => "rejected".to_owned(),
        };
        rows.push(("probe".to_owned(), body));
    }
    rows
}

/// One `label: body` line, `label:` padded to `width`.
pub fn pad_row(label: &str, body: &str, width: usize) -> String {
    format!("{:<width$} {body}", format!("{label}:"))
}

/// Padded `label: body` lines for one usage measurement. `extra_rows` (the
/// login-expiry row) join the width computation and follow the usage rows,
/// so a wider label there still lines every column up.
pub fn format_usage_lines(
    usage: &Map<String, Value>,
    fetched_at: Option<f64>,
    extra_rows: &[(String, String)],
    now: SystemTime,
) -> Vec<String> {
    let mut rows = usage_rows(usage, fetched_at, now);
    rows.extend(extra_rows.iter().cloned());
    let width = rows
        .iter()
        .map(|(l, _)| l.chars().count())
        .max()
        .unwrap_or(0)
        + 1;
    rows.iter()
        .map(|(label, body)| pad_row(label, body, width))
        .collect()
}

/// `(label, body)` for the login-expiry row, or `None` while there is
/// nothing to say ([`oauth::login_time_left`]). Shaped like a window row,
/// the stamp where their reset clock is:
///
/// ```text
/// ├ 7d:     18%   resets Nov 10 16:26  in 2d 23h
/// └ login:        expires Nov 14 03:00  in 5d 12h
/// ```
pub fn login_row(
    login_expires_at: Option<f64>,
    quarantined: bool,
    now: f64,
) -> Option<(String, String)> {
    let left = oauth::login_time_left(login_expires_at, quarantined, now)?;
    let clock = login_expires_at
        .and_then(|at| oauth::login_expiry_clock(at, now))
        .unwrap_or_default();
    let body = if left <= 0.0 {
        format!("{:4}  expired {clock:<12}  re-login needed", "")
    } else {
        format!(
            "{:4}  expires {clock:<12}  in {}",
            "",
            oauth::format_countdown(left)
        )
    };
    Some(("login".to_owned(), body))
}

/// `" · Ultra"` after a slot's header; a lapsed subscription is a
/// highlighted `Free`. No words: a bare "expired" beside an account reads as
/// the OAuth token, and `--json` carries `expired`/`subscriptionStatus`.
///
/// A plan not refreshed in two TTLs carries its age, so a label kept alive
/// by a slot whose profile calls keep failing reads as old.
pub fn plan_marker(env: &Env, p: &Printer, record: Option<&Value>, now: f64) -> String {
    let Some(record) = record.and_then(Value::as_object).filter(|r| !r.is_empty()) else {
        return String::new();
    };
    let plan = record.get("plan").and_then(Value::as_object);
    let label = subscription::plan_label(plan).unwrap_or_else(|| "None".into());
    let painted = if subscription::is_expired(plan) {
        p.yellowed(&label)
    } else {
        p.muted(&label)
    };
    let mut marker = format!(" {} {painted}", p.muted("·"));
    let fetched_at = record
        .get("fetchedAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if now - fetched_at >= 2.0 * subscription::PLAN_TTL_S {
        let age = format_age(env, (fetched_at * 1000.0) as i64);
        marker.push_str(&format!(" {}", p.dimmed(&format!("({age})"))));
    }
    marker
}

/// Styled usage lines (without indent) for one account's entry.
///
/// A sentinel state renders its note, with a "last seen" line when an older
/// measurement exists. A measurement renders its rows, with its age once
/// older than [`USAGE_AGE_NOTE_S`]: a reading only waiting for its next poll
/// carries the age on its last row; one whose latest fetch failed, or that
/// is too old to drive a switch decision, is headed by it instead (with the
/// failure), so no row below reads as current:
///
/// ```text
/// last read 1d ago (http-429)
/// ├ 5h:    ?   reset  Nov 26 03:20
/// └ 7d:  22%   resets Nov 30 22:20  in 2d 23h
/// ```
///
/// Claude Code 2.1.332's usage screen heads a reading it could not refresh
/// the same way ("Showing last-known usage as of ... (couldn't refresh)"). No
/// measurement at all shows "usage unavailable" with the last fetch error. A
/// "login" row ([`login_row`]) ends the block while the stored login is due
/// for renewal, whichever branch.
pub fn usage_entry_lines(
    env: &Env,
    p: &Printer,
    entry: &UsageEntry,
    login_expires_at: Option<f64>,
    account_num: Option<&str>,
) -> Vec<String> {
    let now_t = env.clock.now();
    let now = oauth::epoch_secs(now_t);
    let login = login_row(
        login_expires_at,
        entry.sentinel.as_deref() == Some(USAGE_RELOGIN_REQUIRED),
        now,
    );
    let login_line = login
        .as_ref()
        .map(|(l, b)| p.muted(&pad_row(l, b, l.chars().count() + 1)));
    let connector = |j: usize, n: usize| p.dimmed(if j + 1 == n { "└" } else { "├" });

    if let Some(sentinel) = &entry.sentinel {
        let mut out = vec![p.dimmed(&sentinel_note(sentinel, account_num))];
        let mut children = Vec::new();
        if let Some(seen) = last_seen_note(env, entry)
            && sentinel != USAGE_API_KEY
        {
            children.push(p.muted(&seen));
        }
        if let Some(line) = login_line {
            children.push(line);
        }
        let n = children.len();
        out.extend(
            children
                .iter()
                .enumerate()
                .map(|(j, line)| format!("{} {line}", connector(j, n))),
        );
        return out;
    }
    if let Some(last_good) = &entry.last_good {
        let empty = Map::new();
        let usage = last_good.as_object().unwrap_or(&empty);
        let extra: Vec<(String, String)> = login.into_iter().collect();
        let mut lines = format_usage_lines(usage, entry.fetched_at, &extra, now_t);
        let usage_count = lines.len() - extra.len();
        let mut out = Vec::new();
        if usage_count > 0
            && entry.age_s.is_some_and(|a| a > USAGE_AGE_NOTE_S)
            && let Some(fetched_at) = entry.fetched_at
        {
            let age = format_age(env, (fetched_at * 1000.0) as i64);
            match entry.last_error.as_deref().filter(|e| !e.is_empty()) {
                Some(err) => out.push(p.dimmed(&format!("last read {age} ({})", error_note(err)))),
                None if entry.decision_value().is_none() => {
                    out.push(p.dimmed(&format!("last read {age}")));
                }
                None => lines[usage_count - 1].push_str(&format!(" · {age}")),
            }
        }
        let n = lines.len();
        out.extend(
            lines
                .iter()
                .enumerate()
                .map(|(j, line)| format!("{} {}", connector(j, n), p.muted(line))),
        );
        return out;
    }
    let mut detail = "usage unavailable".to_owned();
    if let Some(err) = entry.last_error.as_deref().filter(|e| !e.is_empty()) {
        detail.push_str(&format!(" ({})", error_note(err)));
    }
    let mut out = vec![p.dimmed(&detail)];
    if let Some(line) = login_line {
        out.push(format!("{} {line}", p.dimmed("└")));
    }
    out
}

/// [`oauth::build_token_status`] relabelled by credential source.
pub fn label_token_status(source: &str, credentials: &str, now: SystemTime) -> Option<String> {
    let status = oauth::build_token_status(credentials, now)?;
    Some(match status.strip_prefix("oauth: ") {
        Some(rest) => format!("{source}: {rest}"),
        None => format!("{source}: {status}"),
    })
}

/// The part of a credential fingerprint that goes in a log line: "sha256:"
/// and 12 hex digits, as the refresh lines print it and as a row's
/// `struckFingerprint` begins.
pub fn fingerprint_head(fingerprint: Option<&str>) -> String {
    fingerprint.unwrap_or_default().chars().take(19).collect()
}

/// Whether two paths name the same directory, symlinks and `..` included.
///
/// Resolved rather than compared as strings: a `$HOME` reached through a
/// symlink spells one directory two ways, and the caller decides which
/// profile a path belongs to (not a Keychain service name, where Claude Code
/// hashes the raw value and resolving would be wrong). Compared as written
/// when either cannot be resolved.
pub fn same_directory(left: &Path, right: &Path) -> bool {
    match (resolve_lenient(left), resolve_lenient(right)) {
        (Ok(l), Ok(r)) => l == r,
        _ => left == right,
    }
}
