//! What the dashboard renders: a snapshot reshaped for the frontend, with the
//! display decisions (lines, countdowns, pace, notes, ranked candidates) made
//! here so the TypeScript side only draws.

use cswap_core::autoswitch::pct_label;
use cswap_core::lines::binding_window;
use cswap_core::models::{AccountSnapshot, AccountsSnapshot};
use cswap_core::oauth;
use cswap_core::pace;
use cswap_core::settings::{AutoSwitchSettings, parse_model_names};
use cswap_core::subscription;
use cswap_core::switch_history::FallbackReport;
use serde::Serialize;
use serde_json::Value;

use crate::format::{self, Display};

/// One usage window's bar.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowView {
    /// `5h`, `7d`, or a model's name.
    pub label: String,
    /// `None` once the recorded reset has passed (the figure is for a window
    /// that ended).
    pub pct: Option<f64>,
    pub reset_in: Option<String>,
    pub reset_passed: bool,
    /// The switch line this window is judged against, for the threshold tick.
    pub line: f64,
    /// Where on-schedule usage would be (weekly windows only).
    pub pace_pct: Option<f64>,
    pub ahead: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub number: String,
    pub email: String,
    pub alias: String,
    pub org: String,
    pub kind: String,
    pub is_active: bool,
    pub switchable: bool,
    pub disabled: bool,
    pub fallback: bool,
    /// The per-account switch line, when set.
    pub threshold: Option<f64>,
    pub priority: i64,
    pub plan: Option<String>,
    /// The sentinel's full note (state and remedy) in place of usage.
    pub note: Option<String>,
    pub windows: Vec<WindowView>,
    /// A refused setup-token probe: `Some(countdown or "")`.
    pub rejected: Option<String>,
    pub spend_pct: Option<f64>,
    /// "12m ago": when the reading was taken.
    pub age: Option<String>,
    pub login_note: Option<String>,
    /// The tray row's one-line summary.
    pub summary: String,
}

/// A ranked switch target in the Auto view.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateView {
    pub number: String,
    pub name: String,
    /// "7d  40% used", "usage unknown", or the sentinel's state.
    pub text: String,
    /// " (line 85%)" once lines differ, globally or for this account.
    pub line: Option<String>,
    pub pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineView {
    /// The persisted on/off choice.
    pub enabled: bool,
    pub running: bool,
    pub dry_run: bool,
    pub failure: Option<String>,
    pub health: String,
    pub attention: bool,
    /// Who hosts the engine: `app` (this app) or `service` (`cswap service`).
    pub host: &'static str,
    /// The background service as last checked; `None` before the first check.
    pub service: Option<ServiceView>,
}

/// The background service, for the dashboard.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceView {
    pub manager: &'static str,
    pub installed: bool,
    pub running: bool,
    pub state: Option<String>,
    pub pid: Option<u32>,
    pub exe: Option<String>,
    pub log: String,
    pub version: Option<String>,
    pub warnings: Vec<String>,
}

impl ServiceView {
    pub fn of(s: &cswap_core::service::ServiceStatus) -> ServiceView {
        ServiceView {
            manager: s.manager.as_str(),
            installed: s.installed,
            running: s.running,
            state: s.state.clone(),
            pid: s.pid,
            exe: s.exe.as_ref().map(|p| p.to_string_lossy().into_owned()),
            log: s.log.to_string_lossy().into_owned(),
            version: s.version.clone(),
            warnings: s.warnings.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotView {
    pub taken_at: f64,
    pub active_number: Option<String>,
    pub accounts: Vec<AccountView>,
    pub candidates: Vec<CandidateView>,
    pub threshold: f64,
    pub weekly_threshold: Option<f64>,
    pub strategy: String,
    pub engine: EngineView,
    /// Time on fallback accounts; `None` while no account is marked one.
    pub fallback: Option<FallbackView>,
}

/// The Overview's fallback card.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FallbackView {
    pub active: bool,
    /// "On fallback for 1h 12m (corp) — 3h this week".
    pub text: String,
    pub entries7d: usize,
    /// "Last entry 14:02: proactive (#1 5h 96% (line 90%))".
    pub last_entry: Option<String>,
}

/// "3h", "1h 12m", "45m": a countdown without a zero minute part.
fn span(seconds: f64) -> String {
    let s = oauth::format_countdown(seconds);
    s.strip_suffix(" 0m")
        .or_else(|| s.strip_suffix(" 0h"))
        .map_or(s.clone(), str::to_owned)
}

/// The fallback card from the report and the snapshot it describes.
pub fn fallback_view(report: &FallbackReport, snap: &AccountsSnapshot, now: f64) -> FallbackView {
    let week = format!("{} this week", span(report.last7d_seconds));
    let name = report.active_account.as_deref().and_then(|n| {
        snap.accounts.iter().find(|a| a.number == n).map(|a| {
            if a.alias.is_empty() {
                a.email.clone()
            } else {
                a.alias.clone()
            }
        })
    });
    let text = match (report.active, report.current_stint_seconds(now)) {
        (true, Some(s)) => format!(
            "On fallback for {} ({}) — {week}",
            span(s),
            name.unwrap_or_default()
        ),
        (true, None) => format!("On fallback ({}) — {week}", name.unwrap_or_default()),
        (false, _) => format!("Not on fallback — {week}"),
    };
    let last_entry = report.last_entry.as_ref().map(|e| {
        let at = chrono::DateTime::from_timestamp(e.ts as i64, 0).unwrap_or_default();
        let now_dt = chrono::DateTime::from_timestamp(now as i64, 0).unwrap_or_default();
        let when = oauth::reset_clock_string(at, now_dt);
        match &e.detail {
            Some(d) => format!("Last entry {when}: {} ({d})", e.trigger),
            None => format!("Last entry {when}: {}", e.trigger),
        }
    });
    FallbackView {
        active: report.active,
        text,
        entries7d: report.entries7d,
        last_entry,
    }
}

/// The lines an account's windows are judged against: the 5h window against
/// the account's own threshold (else the global one); the weekly windows
/// against the weekly line when one is set (a per-account override applies to
/// the 5h window only then), else the same line.
fn lines_for(acc: &AccountSnapshot, settings: &AutoSwitchSettings) -> (f64, f64) {
    let five = acc.policy.threshold.unwrap_or(settings.threshold);
    (five, settings.weekly_threshold.unwrap_or(five))
}

fn window_view(
    label: &str,
    window: Option<&Value>,
    line: f64,
    weekly: bool,
    fetched_at: Option<f64>,
    now: f64,
) -> Option<WindowView> {
    let passed = format::reset_passed(window, now);
    let pct = format::window_pct(window);
    if pct.is_none() && !passed {
        return None;
    }
    let pace = weekly
        .then(|| pace::compute_pace(window, fetched_at))
        .flatten()
        .filter(|_| !passed);
    Some(WindowView {
        label: label.into(),
        pct: if passed { None } else { pct },
        reset_in: format::live_countdown(window, now),
        reset_passed: passed,
        line,
        pace_pct: pace.as_ref().map(|p| p.expected_pct),
        ahead: pace.is_some_and(|p| p.ahead),
    })
}

pub fn account_view(acc: &AccountSnapshot, settings: &AutoSwitchSettings, now: f64) -> AccountView {
    let display = format::display_usage(acc);
    let (five_line, weekly_line) = lines_for(acc, settings);
    let fetched = acc.usage.fetched_at;
    let mut windows = Vec::new();
    let mut rejected = None;
    let mut spend_pct = None;
    if let Display::Reading(usage) = &display {
        windows.extend(window_view(
            "5h",
            usage.get("five_hour"),
            five_line,
            false,
            fetched,
            now,
        ));
        windows.extend(window_view(
            "7d",
            usage.get("seven_day"),
            weekly_line,
            true,
            fetched,
            now,
        ));
        for w in usage
            .get("scoped")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(name) = w
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
            {
                windows.extend(window_view(name, Some(w), weekly_line, true, fetched, now));
            }
        }
        rejected = usage
            .get("rejected")
            .filter(|r| r.is_object())
            .map(|r| format::live_countdown(Some(r), now).unwrap_or_default());
        spend_pct = format::window_pct(usage.get("spend"));
    }
    AccountView {
        number: acc.number.clone(),
        email: acc.email.clone(),
        alias: acc.alias.clone(),
        org: acc.display_tag().to_owned(),
        kind: acc.kind.clone(),
        is_active: acc.is_active,
        switchable: acc.switchable,
        disabled: acc.disabled,
        fallback: acc.fallback,
        threshold: acc.policy.threshold,
        priority: acc.policy.priority,
        plan: subscription::plan_label(acc.subscription_plan.as_ref().and_then(Value::as_object)),
        note: match &display {
            Display::Note(n) => Some(n.clone()),
            _ => None,
        },
        windows,
        rejected,
        spend_pct,
        age: format::reading_age(fetched, now),
        login_note: oauth::format_login_expiry(
            acc.login_expires_at,
            format::quarantined(acc),
            now,
            false,
        ),
        summary: format::usage_summary(&display, now, fetched),
    }
}

/// Switch targets ranked by room under their own switch lines, best first:
/// the engine's own ordering (`autoview._candidates_text`). Same windows
/// (`autoswitch.model`) and lines (per-account, weekly, the global threshold
/// as the ruler every account is scored on), so the ranking shown cannot
/// disagree with the account the engine picks.
pub fn candidates(snap: &AccountsSnapshot, settings: &AutoSwitchSettings) -> Vec<CandidateView> {
    let models = parse_model_names(settings.model.as_deref());
    let weekly = settings.weekly_threshold;
    let mut ranked: Vec<(f64, String, CandidateView)> = Vec::new();
    for acc in &snap.accounts {
        if acc.is_active || !acc.switchable {
            continue;
        }
        let line = acc.policy.threshold.unwrap_or(settings.threshold);
        let binding = binding_window(
            &oauth::relevant_windows(acc.usage.last_good.as_ref(), &models),
            line,
            weekly,
            Some(settings.threshold),
        );
        let name = format::account_name(acc);
        let (key, view) = if let Some(sentinel) = &acc.usage.sentinel {
            let note = cswap_core::switcher::format::sentinel_note(sentinel, Some(&acc.number));
            let text = format::menu_note(&note, format::MENU_NOTE_LIMIT);
            (
                998.0,
                CandidateView {
                    number: acc.number.clone(),
                    name,
                    text,
                    line: None,
                    pct: None,
                },
            )
        } else if let Some(b) = binding {
            let line = (weekly.is_some() || acc.policy.threshold.is_some())
                .then(|| format!("line {}%", pct_label(b.line)));
            let text = format!("{} {:.0}% used", b.label, b.pct);
            (
                -b.line_headroom,
                CandidateView {
                    number: acc.number.clone(),
                    name,
                    text,
                    line,
                    pct: Some(b.pct),
                },
            )
        } else {
            let text = "usage unknown".to_owned();
            (
                999.0,
                CandidateView {
                    number: acc.number.clone(),
                    name,
                    text,
                    line: None,
                    pct: None,
                },
            )
        };
        ranked.push((key, acc.number.clone(), view));
    }
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, _, v)| v).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_card_text() {
        use cswap_core::switch_history::SwitchRecord;
        let now = 1_800_000_000.0;
        let mut corp = account("3", "corp@example.com", reading(10.0, 20.0, now));
        corp.alias = "corp".into();
        let snap = snapshot(
            vec![account("1", "a@x.io", reading(95.0, 50.0, now)), corp],
            Some("3"),
        );
        let entry = SwitchRecord {
            ts: now - 72.0 * 60.0,
            from: Some("1".into()),
            from_email: Some("a@x.io".into()),
            to: "3".into(),
            to_email: "corp@example.com".into(),
            trigger: "proactive".into(),
            from_fallback: false,
            to_fallback: true,
            detail: Some("#1 5h 95% (line 90%)".into()),
        };
        let report = FallbackReport {
            active: true,
            active_account: Some("3".into()),
            since: Some(now - 72.0 * 60.0),
            today_seconds: 72.0 * 60.0,
            last7d_seconds: 3.0 * 3600.0,
            entries7d: 2,
            reset_at: None,
            since_reset_seconds: 3.0 * 3600.0,
            entries_since_reset: 2,
            last_entry: Some(entry),
        };
        let v = fallback_view(&report, &snap, now);
        assert_eq!(v.text, "On fallback for 1h 12m (corp) — 3h this week");
        assert!(
            v.last_entry
                .unwrap()
                .ends_with(": proactive (#1 5h 95% (line 90%))")
        );
        let idle = FallbackReport {
            active: false,
            active_account: None,
            since: None,
            ..report
        };
        assert_eq!(
            fallback_view(&idle, &snap, now).text,
            "Not on fallback — 3h this week"
        );
    }
    use crate::testkit::{account, iso, reading, snapshot};
    use serde_json::json;

    const NOW: f64 = 1_800_000_000.0;

    #[test]
    fn windows_carry_their_lines_and_pace() {
        let mut acc = account("1", "a@x.io", reading(40.0, 90.0, NOW));
        acc.policy.threshold = Some(85.0);
        let settings = AutoSwitchSettings::default();
        let v = account_view(&acc, &settings, NOW);
        assert_eq!(v.windows.len(), 2);
        assert_eq!(
            (v.windows[0].label.as_str(), v.windows[0].line),
            ("5h", 85.0)
        );
        assert_eq!(v.windows[1].line, 85.0);
        assert_eq!(v.windows[0].reset_in.as_deref(), Some("2h 0m"));
        // 4 of 7 days gone: on schedule is ~57%, 90% is ahead.
        assert!(v.windows[1].ahead);
        assert!((v.windows[1].pace_pct.unwrap() - 400.0 / 7.0).abs() < 0.01);
        assert_eq!(v.windows[0].pace_pct, None);
        let weekly = AutoSwitchSettings {
            weekly_threshold: Some(97.0),
            ..AutoSwitchSettings::default()
        };
        let v = account_view(&acc, &weekly, NOW);
        assert_eq!((v.windows[0].line, v.windows[1].line), (85.0, 97.0));
    }

    #[test]
    fn passed_resets_and_notes() {
        let usage = json!({
            "five_hour": {"pct": 99.0, "resets_at": iso(NOW - 10.0)},
            "scoped": [{"name": "Fable", "pct": 20.0}],
            "rejected": {},
        });
        let v = account_view(
            &account("1", "a@x.io", usage),
            &AutoSwitchSettings::default(),
            NOW,
        );
        assert_eq!(v.windows[0].pct, None);
        assert!(v.windows[0].reset_passed);
        assert_eq!(v.windows[1].label, "Fable");
        assert_eq!(v.rejected.as_deref(), Some(""));
        let mut dead = account("2", "b@x.io", Value::Null);
        dead.usage.sentinel = Some(cswap_core::json_output::USAGE_RELOGIN_REQUIRED.into());
        let v = account_view(&dead, &AutoSwitchSettings::default(), NOW);
        assert!(v.note.unwrap().starts_with("re-login needed"));
        assert!(v.windows.is_empty());
    }

    #[test]
    fn candidates_rank_by_room_under_their_lines() {
        let active = account("1", "a@x.io", reading(95.0, 50.0, NOW));
        let busy = account("2", "b@x.io", reading(70.0, 10.0, NOW));
        let idle = account("3", "c@x.io", reading(5.0, 20.0, NOW));
        let unknown = account("4", "d@x.io", Value::Null);
        let mut api = account("5", "e@x.io", Value::Null);
        api.switchable = false;
        let mut strict = account("6", "f@x.io", reading(39.0, 10.0, NOW));
        strict.policy.threshold = Some(40.0);
        let snap = snapshot(vec![active, busy, idle, unknown, api, strict], Some("1"));
        let c = candidates(&snap, &AutoSwitchSettings::default());
        let order: Vec<&str> = c.iter().map(|c| c.number.as_str()).collect();
        assert_eq!(order, ["3", "2", "6", "4"]);
        assert_eq!(c[0].text, "7d 20% used");
        assert_eq!(c[0].line, None);
        assert_eq!(c[2].line.as_deref(), Some("line 40%"));
        assert_eq!(c[3].text, "usage unknown");
    }
}
