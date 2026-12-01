//! Display text for the tray: the title, account rows, the health row and the
//! switch history. Ports the pure helpers of `menubar.py`.
//!
//! Everything here is a function of an [`AccountsSnapshot`] (or one of its
//! accounts), the tray settings and the time, so it is tested without a tray.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cswap_core::json_output::USAGE_RELOGIN_REQUIRED;
use cswap_core::models::{AccountSnapshot, AccountsSnapshot};
use cswap_core::oauth;
use cswap_core::pace;
use cswap_core::switcher::format::sentinel_note;
use serde_json::Value;

use crate::settings::TraySettings;

/// The app's glyph, used where the tray shows text without its icon.
pub const ICON: &str = "⇄";
pub const SWITCH_HISTORY_LIMIT: usize = 10;
/// How long an identical engine error stays quiet after being surfaced. The
/// engine retries every tick, so an unconditional notification is a storm; an
/// unconditional drop is how a broken auto-switch looks healthy for days.
pub const ENGINE_ERROR_REPEAT_S: f64 = 3600.0;
pub const MENU_NOTE_LIMIT: usize = 40;
/// A reading older than this many display intervals is called stale in the
/// health row, but never sooner than [`STALE_USAGE_FLOOR_S`]: while the
/// engine runs, the display reads store-only and the engine polls the active
/// account on its own cadence, so three short display intervals would be too
/// strict.
pub const STALE_REFRESH_INTERVALS: u64 = 3;
pub const STALE_USAGE_FLOOR_S: f64 = 15.0 * 60.0;

/// What an account row shows for usage: a sentinel's note, the last good
/// reading, or nothing known.
#[derive(Debug, Clone, PartialEq)]
pub enum Display {
    Note(String),
    Reading(Value),
    Unknown,
}

/// `_account_display_usage`: the sentinel's human note, else the last-good
/// measurement, else unknown.
pub fn display_usage(acc: &AccountSnapshot) -> Display {
    if let Some(sentinel) = &acc.usage.sentinel {
        return Display::Note(sentinel_note(sentinel, Some(&acc.number)));
    }
    match &acc.usage.last_good {
        Some(v) => Display::Reading(v.clone()),
        None => Display::Unknown,
    }
}

/// Whether the account's stored login is dead (quarantined by its sentinel).
pub fn quarantined(acc: &AccountSnapshot) -> bool {
    acc.usage.sentinel.as_deref() == Some(USAGE_RELOGIN_REQUIRED)
}

pub fn system_time(now: f64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs_f64(now.max(0.0))
}

pub fn window_pct(window: Option<&Value>) -> Option<f64> {
    window?.get("pct")?.as_f64()
}

/// Time until a window resets, computed live from its `resets_at`.
///
/// The stored `countdown` string is frozen at fetch time, so a last-good
/// entry would show a wrong remaining time; the absolute `resets_at` stays
/// right. `None` without a `resets_at` or once it has passed.
pub fn live_countdown(window: Option<&Value>, now: f64) -> Option<String> {
    let ts = pace::parse_iso_timestamp(window?.get("resets_at")?.as_str()?)?;
    let remaining = (ts - now) as i64;
    if remaining <= 0 {
        return None;
    }
    Some(oauth::format_countdown(remaining as f64))
}

pub fn reset_passed(window: Option<&Value>, now: f64) -> bool {
    oauth::window_reset_passed(window, system_time(now))
}

/// A window's figure for the title: `"47%"`, or `"?"` once its recorded reset
/// has passed (the stored figure describes the window that ended). The
/// placeholder keeps the other figures in place, since the title tells 5h from
/// 7d by position alone. `None` for a window the account lacks.
fn title_figure(window: Option<&Value>, now: f64) -> Option<String> {
    if reset_passed(window, now) {
        return Some("?".into());
    }
    window_pct(window).map(|p| format!("{p:.0}%"))
}

/// The state half of a sentinel note, sized for a menu row.
///
/// Sentinel notes carry a remedy after an em dash ("re-login needed — refresh
/// token dead; run: cswap login"). A menu is as wide as its widest row, so the
/// row keeps the state and the dashboard shows the full note.
pub fn menu_note(note: &str, limit: usize) -> String {
    let state = note.split(" — ").next().unwrap_or(note).trim();
    if state.chars().count() > limit {
        let cut: String = state.chars().take(limit - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        state.to_owned()
    }
}

fn scoped_windows(usage: &Value) -> &[Value] {
    usage
        .get("scoped")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// One-line usage summary for an account row; reset countdowns are live.
///
/// `fetched_at` is the measurement's fetch time, used only to flag a weekly
/// window that is meaningfully ahead of pace, never the 5h one.
pub fn usage_summary(display: &Display, now: f64, fetched_at: Option<f64>) -> String {
    let usage = match display {
        Display::Note(note) => return menu_note(note, MENU_NOTE_LIMIT),
        Display::Unknown => return "usage unavailable".into(),
        Display::Reading(v) => v,
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(rejected) = usage.get("rejected").filter(|r| r.is_object()) {
        // A refused setup-token probe leads the row: the account is at its
        // limit until the refusal ends, however low the windows below read.
        let mut seg = "rejected (!)".to_owned();
        if let Some(c) = live_countdown(Some(rejected), now) {
            seg += &format!(" ({c})");
        }
        parts.push(seg);
    }
    for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
        let window = usage.get(key);
        if reset_passed(window, now) {
            parts.push(format!("{label} ?"));
            continue;
        }
        if let Some(pct) = window_pct(window) {
            let mut seg = format!("{label} {pct:.0}%");
            if key == "seven_day" && pace::compute_pace(window, fetched_at).is_some_and(|p| p.ahead)
            {
                seg += " (ahead)";
            }
            if let Some(c) = live_countdown(window, now) {
                seg += &format!(" ({c})");
            }
            parts.push(seg);
        }
    }
    for window in scoped_windows(usage) {
        let name = window.get("name").and_then(Value::as_str).unwrap_or("");
        if reset_passed(Some(window), now) {
            if !name.is_empty() {
                parts.push(format!("{name} ?"));
            }
            continue;
        }
        if let Some(pct) = window_pct(Some(window))
            && !name.is_empty()
        {
            let mut seg = format!("{name} {pct:.0}%");
            if pct >= 100.0 {
                seg += " (!)"; // maxed model: the usual reason to switch
            } else if pace::compute_pace(Some(window), fetched_at).is_some_and(|p| p.ahead) {
                seg += " (ahead)";
            }
            if let Some(c) = live_countdown(Some(window), now) {
                seg += &format!(" ({c})");
            }
            parts.push(seg);
        }
    }
    if let Some(pct) = window_pct(usage.get("spend")) {
        parts.push(format!("$ {pct:.0}%"));
    }
    if parts.is_empty() {
        "usage unavailable".into()
    } else {
        parts.join(" · ")
    }
}

/// `alias  (email)`, or the email alone.
pub fn account_name(acc: &AccountSnapshot) -> String {
    if acc.alias.is_empty() {
        acc.email.clone()
    } else {
        format!("{}  ({})", acc.alias, acc.email)
    }
}

/// One account row's menu label.
///
/// Ends with `· re-login in 5d 12h` while the slot's stored login is due, last
/// so its position is what stays constant in a proportional-font menu row.
pub fn format_account_label(acc: &AccountSnapshot, now: f64) -> String {
    let mut markers = String::new();
    if acc.disabled {
        markers += "  (disabled)";
    }
    if acc.fallback {
        markers += "  (fallback)";
    }
    let summary = usage_summary(&display_usage(acc), now, acc.usage.fetched_at);
    let row = format!("{}  {}{markers}  {summary}", acc.number, account_name(acc));
    match oauth::format_login_expiry(acc.login_expires_at, quarantined(acc), now, false) {
        Some(note) => format!("{row} · {note}"),
        None => row,
    }
}

/// Email text before '@', truncated with a trailing '*' marker.
pub fn local_part(email: &str, limit: usize) -> String {
    let local = email.split('@').next().unwrap_or(email);
    if local.chars().count() > limit {
        let cut: String = local.chars().take(limit - 1).collect();
        format!("{cut}*")
    } else {
        local.to_owned()
    }
}

/// The tray title: the active account's name, its 5h/7d figures, the reset
/// countdown and per-model figures, per the settings.
///
/// `attention` prefixes a warning sign: auto-switch is enabled but not
/// running, which the closed menu would otherwise never show. The app icon is
/// drawn separately; an empty string means "icon only".
pub fn format_title(
    active: Option<&AccountSnapshot>,
    settings: &TraySettings,
    now: f64,
    attention: bool,
) -> String {
    let warn = if attention { "⚠" } else { "" };
    let Some(acc) = active else {
        return warn.into();
    };
    let mut segments: Vec<String> = Vec::new();
    if settings.show_account_name {
        segments.push(if acc.alias.is_empty() {
            local_part(&acc.email, 12)
        } else {
            acc.alias.clone()
        });
    }
    let display = display_usage(acc);
    let empty = Value::Null;
    let usage = match &display {
        Display::Reading(v) => v,
        _ => &empty,
    };
    if usage.get("rejected").is_some_and(Value::is_object) {
        segments.push("rejected (!)".into());
    }
    let mut countdown: Option<String> = None;
    for (key, shown_in) in [("five_hour", ["5h", "both"]), ("seven_day", ["7d", "both"])] {
        if !shown_in.contains(&settings.title_pct.as_str()) {
            continue;
        }
        let window = usage.get(key);
        if let Some(figure) = title_figure(window, now) {
            segments.push(figure);
            if countdown.is_none() {
                countdown = live_countdown(window, now);
            }
        }
    }
    if settings.title_countdown
        && let Some(c) = countdown
    {
        segments.push(c);
    }
    if settings.title_scoped {
        for window in scoped_windows(usage) {
            let name = window.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(figure) = title_figure(Some(window), now)
                && !name.is_empty()
            {
                segments.push(format!("{name} {figure}"));
            }
        }
    }
    let text = segments.join(" · ");
    match (attention, text.is_empty()) {
        (_, true) => warn.into(),
        (true, false) => format!("{warn} {text}"),
        (false, false) => text,
    }
}

/// The tooltip: where Windows and Linux show what macOS puts in the title.
pub fn tooltip(title: &str) -> String {
    if title.is_empty() {
        "cswap".into()
    } else {
        format!("cswap · {title}")
    }
}

fn age_text(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    if seconds < 60 {
        return "just now".into();
    }
    let (minutes, hours, days) = (seconds / 60, seconds / 3600, seconds / 86400);
    if hours < 1 {
        format!("{minutes}m ago")
    } else if days < 1 {
        format!("{hours}h {}m ago", minutes % 60)
    } else {
        format!("{days}d {}h ago", hours % 24)
    }
}

/// Human age of a reading (`"just now"`, `"12m ago"`), for the dashboard.
pub fn reading_age(fetched_at: Option<f64>, now: f64) -> Option<String> {
    fetched_at.map(|f| age_text(now - f))
}

/// Seconds since the active account's usage was last read.
///
/// The health row dates the measurement, not the display's last look at the
/// store: a store-only refresh would otherwise call a two-hour-old reading
/// "just now".
pub fn active_usage_age(snapshot: Option<&AccountsSnapshot>, now: f64) -> Option<f64> {
    let acc = snapshot?.accounts.iter().find(|a| a.is_active)?;
    acc.usage.fetched_at.map(|f| (now - f).max(0.0))
}

/// The menu's first row: `(label, attention)`.
///
/// Four states hide behind "the icon is there": auto-switch off, enabled and
/// running, enabled with no engine (it failed to start or its thread ended),
/// and usage that stopped being read. `attention` marks the state that needs
/// a click (restart), so the caller wires the row and flags the title.
///
/// The row also names the engine's host: this app, or the background service
/// (`cswap service`), where `auto_enabled` is "installed" and `engine_running`
/// is the service running, and the click starts it.
pub fn health_label(
    auto_enabled: bool,
    engine_running: bool,
    service: bool,
    usage_age: Option<f64>,
    refresh_interval: u64,
) -> (String, bool) {
    let (status, attention) = match (service, auto_enabled, engine_running) {
        (false, false, _) => ("Auto-switch off", false),
        (false, true, true) => ("Auto-switch running in this app", false),
        (false, true, false) => ("⚠ Auto-switch stopped, click to restart", true),
        (true, _, true) => ("Auto-switch running as a background service", false),
        (true, _, false) => ("⚠ Auto-switch service stopped, click to start", true),
    };
    let stale_after =
        ((STALE_REFRESH_INTERVALS * refresh_interval) as f64).max(STALE_USAGE_FLOOR_S);
    let usage = match usage_age {
        None => "no usage reading yet".to_owned(),
        Some(age) if age > stale_after => format!("usage stale, read {}", age_text(age)),
        Some(age) => format!("usage read {}", age_text(age)),
    };
    (format!("{status} · {usage}"), attention)
}

/// Recent switches from the log, most recent first.
///
/// Reads the `Switched from account X to Y` lines the switcher logs and pairs
/// each with its timestamp trimmed to the minute: `"3 → 1   2026-06-27 02:06"`.
/// Unparseable lines are skipped.
pub fn parse_switch_history(log_text: &str, limit: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in log_text.lines() {
        let Some((from, to)) = switch_pair(line) else {
            continue;
        };
        let stamp: String = line
            .split(" - ")
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(16)
            .collect();
        out.push(format!("{from} → {to}   {stamp}"));
    }
    let start = out.len().saturating_sub(limit);
    out.drain(start..).rev().collect()
}

fn switch_pair(line: &str) -> Option<(&str, &str)> {
    const HEAD: &str = "Switched from account ";
    let rest = &line[line.find(HEAD)? + HEAD.len()..];
    let from_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    let (from, rest) = rest.split_at(from_len);
    let rest = rest.strip_prefix(" to ")?;
    let to_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if from.is_empty() || to_len == 0 {
        return None;
    }
    Some((from, &rest[..to_len]))
}

/// Rate limit for engine error notifications: a message not surfaced within
/// [`ENGINE_ERROR_REPEAT_S`] is surfaced, otherwise it stays quiet. Keyed per
/// message (digits folded, so a changing id or count is still one error), so
/// two errors alternating tick by tick cannot defeat the limit.
#[derive(Debug, Default)]
pub struct ErrorThrottle {
    surfaced: HashMap<String, f64>,
}

impl ErrorThrottle {
    /// `now` is a monotonic clock in seconds.
    pub fn should_surface(&mut self, message: &str, now: f64) -> bool {
        if message.is_empty() {
            return false;
        }
        let mut key = String::with_capacity(message.len());
        let mut in_digits = false;
        for c in message.chars() {
            if c.is_ascii_digit() {
                if !in_digits {
                    key.push('#');
                }
                in_digits = true;
            } else {
                key.push(c);
                in_digits = false;
            }
        }
        self.surfaced
            .retain(|_, t| now - *t < ENGINE_ERROR_REPEAT_S);
        if self.surfaced.contains_key(&key) {
            return false;
        }
        self.surfaced.insert(key, now);
        true
    }
}

/// A log line of an account's 5h and 7d limits, with each window's absolute
/// reset `clock` (log lines are already timestamped). `None` without a
/// numeric window.
pub fn format_usage_log(email: &str, usage: Option<&Value>) -> Option<String> {
    let usage = usage?;
    let mut parts = Vec::new();
    for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
        let window = usage.get(key);
        let Some(pct) = window_pct(window) else {
            continue;
        };
        let mut seg = format!("{label} {pct:.0}%");
        if let Some(clock) = window
            .and_then(|w| w.get("clock"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
        {
            seg += &format!(" (resets {clock})");
        }
        parts.push(seg);
    }
    (!parts.is_empty()).then(|| format!("usage {email}: {}", parts.join(" · ")))
}

/// De-dupe key for usage logging: the (5h, 7d) percentages only, so an idle
/// account is not logged again every cycle as its reset clock moves.
pub fn usage_log_key(usage: Option<&Value>) -> (Option<f64>, Option<f64>) {
    let get = |k| usage.and_then(|u| window_pct(u.get(k)));
    (get("five_hour"), get("seven_day"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{account, iso, reading};
    use serde_json::json;

    const NOW: f64 = 1_800_000_000.0;

    #[test]
    fn title_shows_name_figures_and_countdown() {
        let mut acc = account("1", "averylongname@example.com", reading(47.0, 63.0, NOW));
        acc.is_active = true;
        let s = TraySettings::default();
        assert_eq!(
            format_title(Some(&acc), &s, NOW, false),
            "averylongna* · 47% · 63% · 2h 0m"
        );
        acc.alias = "work".into();
        assert_eq!(
            format_title(Some(&acc), &s, NOW, false),
            "work · 47% · 63% · 2h 0m"
        );
        let off = TraySettings {
            title_countdown: false,
            title_pct: "7d".into(),
            ..TraySettings::default()
        };
        assert_eq!(format_title(Some(&acc), &off, NOW, false), "work · 63%");
    }

    #[test]
    fn title_without_account_or_with_attention() {
        let s = TraySettings::default();
        assert_eq!(format_title(None, &s, NOW, false), "");
        assert_eq!(format_title(None, &s, NOW, true), "⚠");
        let acc = account("1", "me@x.io", reading(10.0, 20.0, NOW));
        assert!(format_title(Some(&acc), &s, NOW, true).starts_with("⚠ me · 10%"));
        let bare = TraySettings {
            show_account_name: false,
            title_pct: "off".into(),
            ..TraySettings::default()
        };
        assert_eq!(format_title(Some(&acc), &bare, NOW, false), "");
        assert_eq!(tooltip(""), "cswap");
        assert_eq!(tooltip("me · 10%"), "cswap · me · 10%");
    }

    #[test]
    fn title_marks_a_passed_reset_and_rejected_and_models() {
        let usage = json!({
            "five_hour": {"pct": 90.0, "resets_at": iso(NOW - 60.0)},
            "seven_day": {"pct": 40.0, "resets_at": iso(NOW + 86400.0 * 2.0)},
            "rejected": {"resets_at": iso(NOW + 600.0)},
            "scoped": [{"name": "Fable", "pct": 100.0, "resets_at": iso(NOW + 3600.0)}],
        });
        let acc = account("1", "me@x.io", usage);
        let s = TraySettings {
            title_scoped: true,
            ..TraySettings::default()
        };
        assert_eq!(
            format_title(Some(&acc), &s, NOW, false),
            "me · rejected (!) · ? · 40% · 2d 0h · Fable 100%"
        );
    }

    #[test]
    fn account_label_carries_markers_pace_and_relogin() {
        let mut acc = account("2", "me@x.io", reading(5.0, 50.0, NOW));
        acc.alias = "home".into();
        acc.disabled = true;
        acc.fallback = true;
        acc.login_expires_at = Some(NOW + 2.0 * 86400.0 + 3600.0);
        let label = format_account_label(&acc, NOW);
        assert!(
            label.starts_with("2  home  (me@x.io)  (disabled)  (fallback)  5h 5% (2h 0m) · 7d 50%"),
            "{label}"
        );
        assert!(label.ends_with(" · re-login in 2d 1h"), "{label}");
    }

    #[test]
    fn sentinel_rows_show_the_state_half() {
        let mut acc = account("3", "me@x.io", Value::Null);
        acc.usage.last_good = None;
        acc.usage.sentinel = Some(USAGE_RELOGIN_REQUIRED.into());
        let label = format_account_label(&acc, NOW);
        assert!(label.starts_with("3  me@x.io  re-login needed"), "{label}");
        assert!(!label.contains(" — "));
        assert_eq!(menu_note("a — b", 40), "a");
        assert_eq!(
            menu_note(&"x".repeat(50), 10),
            format!("{}…", "x".repeat(9))
        );
        assert_eq!(
            usage_summary(&Display::Unknown, NOW, None),
            "usage unavailable"
        );
    }

    #[test]
    fn summary_flags_maxed_models_and_spend() {
        let usage = json!({
            "five_hour": {"pct": 12.0},
            "scoped": [{"name": "Fable", "pct": 100.0}, {"pct": 3.0}],
            "spend": {"pct": 33.4},
        });
        assert_eq!(
            usage_summary(&Display::Reading(usage), NOW, None),
            "5h 12% · Fable 100% (!) · $ 33%"
        );
    }

    #[test]
    fn health_row_states() {
        assert_eq!(
            health_label(false, false, false, None, 60),
            ("Auto-switch off · no usage reading yet".into(), false)
        );
        assert_eq!(
            health_label(true, true, false, Some(30.0), 60).0,
            "Auto-switch running in this app · usage read just now"
        );
        let (label, attention) = health_label(true, false, false, Some(3.0 * 3600.0), 60);
        assert!(attention);
        assert_eq!(
            label,
            "⚠ Auto-switch stopped, click to restart · usage stale, read 3h 0m ago"
        );
        // The floor: 3 × 30 s would call a 10-minute reading stale.
        assert_eq!(
            health_label(true, true, false, Some(600.0), 30).0,
            "Auto-switch running in this app · usage read 10m ago"
        );
        assert_eq!(
            health_label(true, true, true, Some(30.0), 60).0,
            "Auto-switch running as a background service · usage read just now"
        );
        let (label, attention) = health_label(true, false, true, None, 60);
        assert!(attention);
        assert!(label.starts_with("⚠ Auto-switch service stopped, click to start"));
    }

    #[test]
    fn active_age_dates_the_measurement() {
        let mut acc = account("1", "me@x.io", reading(1.0, 1.0, NOW));
        acc.is_active = true;
        acc.usage.fetched_at = Some(NOW - 90.0);
        let snap = AccountsSnapshot {
            active_number: Some("1".into()),
            accounts: vec![acc],
            taken_at: NOW,
        };
        assert_eq!(active_usage_age(Some(&snap), NOW), Some(90.0));
        assert_eq!(active_usage_age(None, NOW), None);
    }

    #[test]
    fn switch_history_is_most_recent_first_and_limited() {
        let log = "\
2026-06-27 02:06:11,123 - INFO - Switched from account 3 to 1
garbage line
2026-06-27 03:00:00,000 - INFO - Switched from account 1 to 2
2026-06-27 03:01:00,000 - INFO - Switched from account x to 2
2026-06-28 09:15:59,999 - INFO - Switched from account 2 to 10
";
        assert_eq!(
            parse_switch_history(log, 10),
            vec![
                "2 → 10   2026-06-28 09:15",
                "1 → 2   2026-06-27 03:00",
                "3 → 1   2026-06-27 02:06",
            ]
        );
        assert_eq!(
            parse_switch_history(log, 1),
            vec!["2 → 10   2026-06-28 09:15"]
        );
        assert!(parse_switch_history("", 10).is_empty());
    }

    #[test]
    fn error_throttle_per_message_with_digits_folded() {
        let mut t = ErrorThrottle::default();
        assert!(t.should_surface("refresh failed for account 3", 0.0));
        assert!(!t.should_surface("refresh failed for account 4", 10.0));
        assert!(t.should_surface("keychain locked", 11.0));
        assert!(!t.should_surface("", 12.0));
        assert!(t.should_surface("refresh failed for account 3", ENGINE_ERROR_REPEAT_S + 1.0));
    }

    #[test]
    fn usage_log_lines() {
        let usage = json!({
            "five_hour": {"pct": 10.0, "clock": "20:39"},
            "seven_day": {"pct": 55.0},
        });
        assert_eq!(
            format_usage_log("me@x.io", Some(&usage)).unwrap(),
            "usage me@x.io: 5h 10% (resets 20:39) · 7d 55%"
        );
        assert_eq!(
            format_usage_log("me@x.io", Some(&json!({"spend": {"pct": 1}}))),
            None
        );
        assert_eq!(usage_log_key(Some(&usage)), (Some(10.0), Some(55.0)));
    }

    #[test]
    fn local_part_truncates() {
        assert_eq!(local_part("short@x.io", 12), "short");
        assert_eq!(local_part("abcdefghijklmnop@x.io", 12), "abcdefghijk*");
    }
}
