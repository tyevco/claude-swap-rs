//! Ports `test_switcher.py`'s `TestFormatUsageLines` and
//! `TestUsageEntryLinesAge`, plus the sentinel, plan-marker and token-status
//! helpers. Rendered plain (no colour), against the harness clock.

use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::json_output::{USAGE_API_KEY, USAGE_RELOGIN_REQUIRED};
use crate::oauth;
use crate::printer::Printer;
use crate::switcher::format::*;
use crate::switcher::testkit::Harness;
use crate::usage_store::UsageEntry;

fn now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600) // the FakeClock start
}

fn at(offset_s: i64) -> String {
    let t: DateTime<Utc> = (now() + Duration::from_secs(0)).into();
    (t + chrono::Duration::seconds(offset_s)).to_rfc3339()
}

fn lines(usage: Value) -> Vec<String> {
    format_usage_lines(usage.as_object().unwrap(), None, &[], now())
}

fn lines_at(usage: Value, fetched_at: f64) -> Vec<String> {
    format_usage_lines(usage.as_object().unwrap(), Some(fetched_at), &[], now())
}

fn epoch(t: SystemTime) -> f64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

// -- TestFormatUsageLines --------------------------------------------------

#[test]
fn scoped_lines_render_per_model_with_at_limit_marker() {
    let out = lines(json!({
        "five_hour": {"pct": 7.0, "clock": "20:39", "countdown": "1h 30m"},
        "seven_day": {"pct": 72.0, "clock": "21:59", "countdown": "3h"},
        "scoped": [{"name": "Fable", "pct": 100.0, "clock": "21:59", "countdown": "3h"}],
    }));
    assert!(out[0].starts_with("5h:"));
    assert!(out[1].starts_with("7d:"));
    assert!(out[2].starts_with("Fable:"));
    assert!(out[2].contains("100%"));
    assert!(out[2].trim_end().ends_with("(!)"));
}

#[test]
fn scoped_under_limit_has_no_marker() {
    let out = lines(
        json!({"scoped": [{"name": "Fable", "pct": 40.0, "clock": "21:59", "countdown": "3h"}]}),
    );
    assert_eq!(out.len(), 1);
    assert!(out[0].starts_with("Fable:"));
    assert!(out[0].contains("40%") && out[0].contains("resets 21:59") && out[0].contains("in 3h"));
    assert!(!out[0].trim_end().ends_with("(!)"));
}

#[test]
fn scoped_without_clock_renders_pct_only() {
    assert_eq!(
        lines(json!({"scoped": [{"name": "Fable", "pct": 100.0}]})),
        vec!["Fable: 100%  (!)"]
    );
}

#[test]
fn window_without_a_figure_renders_as_unknown_not_zero() {
    let out = lines(json!({
        "five_hour": {"pct": null, "clock": "20:39", "countdown": "1h 30m"},
        "seven_day": {"pct": 72.0},
    }));
    assert_eq!(out[0], "5h:    ?   resets 20:39         in 1h 30m");
    assert_eq!(out[1], "7d:  72%");
    assert_eq!(lines(json!({"seven_day": {"pct": null}})), vec!["7d:    ?"]);
    let line = &lines_at(
        json!({"seven_day": {"pct": null, "resets_at": at(86400)}}),
        epoch(now()),
    )[0];
    assert!(line.starts_with("7d:    ?") && !line.contains("pace"));
}

#[test]
fn countdown_is_recomputed_from_resets_at() {
    let out = lines(json!({"seven_day": {
        "pct": 62.0, "resets_at": at(2 * 3600 + 30 * 60), "clock": "15:59", "countdown": "17h 0m"}}));
    assert!(out[0].contains("in 2h"), "{}", out[0]);
    assert!(!out[0].contains("17h"));
}

#[test]
fn reset_falls_back_to_cached_strings() {
    for usage in [
        json!({"seven_day": {"pct": 62.0, "clock": "15:59", "countdown": "17h 0m"}}),
        json!({"seven_day": {"pct": 62.0, "resets_at": "not-a-date", "clock": "15:59", "countdown": "17h 0m"}}),
    ] {
        let line = &lines(usage)[0];
        assert!(
            line.contains("resets 15:59") && line.contains("in 17h 0m"),
            "{line}"
        );
    }
}

#[test]
fn spend_clock_is_recomputed_from_resets_at() {
    let resets_at = at(2 * 3600);
    let expected = oauth::format_reset(&resets_at, now()).unwrap().1;
    let line = &lines(json!({"spend": {
        "used": 1.0, "limit": 10.0, "pct": 10.0, "currency": "USD",
        "resets_at": resets_at, "clock": "stale-clock"}}))[0];
    assert!(line.contains(&format!("resets {expected}")), "{line}");
    assert!(!line.contains("stale-clock"));
    assert!(line.ends_with("$1.00 / $10.00"));
}

#[test]
fn spend_amounts_group_thousands() {
    let line = &lines(json!({"spend": {"used": 1234.5, "limit": 1234567.0, "pct": 0.1}}))[0];
    assert_eq!(line, "$$:   0%   $1,234.50 / $1,234,567.00");
}

#[test]
fn no_scoped_key_renders_only_standard_windows() {
    let out = lines(json!({"five_hour": {"pct": 7.0}, "seven_day": {"pct": 72.0}}));
    assert!(out.iter().all(|l| !l.starts_with("Fable:")));
}

#[test]
fn scoped_labels_align_columns_with_standard_windows() {
    let out = lines(json!({
        "five_hour": {"pct": 0.0},
        "seven_day": {"pct": 62.0, "clock": "Jul 5 08:59", "countdown": "1d 19h"},
        "scoped": [{"name": "Fable", "pct": 100.0, "clock": "Jul 5 08:59", "countdown": "1d 19h"}],
    }));
    assert_eq!(out[0], "5h:      0%");
    assert!(out[1].starts_with("7d:     62%   resets Jul 5 08:59"));
    assert!(out[2].starts_with("Fable: 100%   resets Jul 5 08:59"));
    let cols: std::collections::BTreeSet<usize> =
        out.iter().map(|l| l.find('%').unwrap()).collect();
    assert_eq!(cols.len(), 1);
}

#[test]
fn standard_windows_alone_keep_the_legacy_layout() {
    assert_eq!(
        lines(json!({"five_hour": {"pct": 7.0, "clock": "20:39", "countdown": "1h 30m"}})),
        vec!["5h:   7%   resets 20:39         in 1h 30m"]
    );
}

#[test]
fn pace_markers() {
    let t = epoch(now());
    // 2 days into the week at 50%: far ahead of the ~29% expected.
    let ahead = lines_at(
        json!({"seven_day": {"pct": 50.0, "resets_at": at(5 * 86400)}}),
        t,
    );
    assert!(ahead[0].contains("(ahead of pace)"));
    // Never on the 5h window.
    let five = lines_at(
        json!({"five_hour": {"pct": 90.0, "resets_at": at(4 * 3600)}}),
        t,
    );
    assert!(!five[0].contains("pace"));
    // Scoped windows under their limit get it too.
    let scoped = lines_at(
        json!({"scoped": [{"name": "Fable", "pct": 50.0, "resets_at": at(5 * 86400)}]}),
        t,
    );
    assert!(scoped[0].contains("(ahead of pace)") && !scoped[0].contains("(!)"));
    // No fetched_at: not computable.
    let none = lines(json!({"seven_day": {"pct": 50.0, "resets_at": at(6 * 86400)}}));
    assert!(!none[0].contains("pace"));
    // Just reset: suppressed.
    let fresh = lines_at(
        json!({"seven_day": {"pct": 50.0, "resets_at": at(7 * 86400 - 3600)}}),
        t,
    );
    assert!(!fresh[0].contains("pace"));
}

#[test]
fn window_past_its_reset_has_no_figure_and_no_marker() {
    let passed = at(-43 * 3600);
    let ahead = at(3 * 86400 + 30 * 60);
    let out = lines_at(
        json!({
            "five_hour": {"pct": 19.0, "resets_at": passed},
            "seven_day": {"pct": 22.0, "resets_at": ahead},
            "scoped": [{"name": "Fable", "pct": 100.0, "resets_at": passed}],
        }),
        epoch(now()),
    );
    let clock = oauth::format_reset(&passed, now()).unwrap().1;
    assert_eq!(out[0], format!("5h:       ?   reset  {clock}"));
    assert_eq!(out[2], format!("Fable:    ?   reset  {clock}"));
    assert!(out[1].starts_with("7d:     22%   resets ") && out[1].contains("in 3d 0h"));
    let ahead_clock = oauth::format_reset(&ahead, now()).unwrap().1;
    assert_eq!(out[0].find(&clock), out[1].find(&ahead_clock));
}

#[test]
fn weekly_window_past_its_reset_is_not_measured_against_pace() {
    let fetched = epoch(now()) - 2.0 * 86400.0;
    let line = &lines_at(
        json!({"seven_day": {"pct": 90.0, "resets_at": at(-86400)}}),
        fetched,
    )[0];
    assert!(line.starts_with("7d:    ?   reset ") && !line.contains("pace"));
}

#[test]
fn rejected_probe_row() {
    assert_eq!(lines(json!({"rejected": {}})), vec!["probe: rejected"]);
    let out = lines(json!({"rejected": {"resets_at": at(3600)}}));
    assert!(out[0].starts_with("probe: rejected   until ") && out[0].contains("in 1h"));
}

// -- TestUsageEntryLinesAge ------------------------------------------------

fn entry(h: &Harness, age_s: f64, five_hour_resets_in_s: i64) -> UsageEntry {
    let now = epoch(h.env.clock.now());
    UsageEntry {
        last_good: Some(json!({
            "five_hour": {"pct": 19.0, "resets_at": at(five_hour_resets_in_s)},
            "seven_day": {"pct": 22.0, "resets_at": at(3 * 86400)},
            "scoped": [{"name": "Fable", "pct": 0.0, "resets_at": at(3 * 86400)}],
        })),
        fetched_at: Some(now - age_s),
        age_s: Some(age_s),
        ..UsageEntry::default()
    }
}

fn render(h: &Harness, e: &UsageEntry) -> Vec<String> {
    usage_entry_lines(&h.env, &Printer::default(), e, None, None)
}

#[test]
fn reading_frozen_by_a_429_is_headed_and_its_passed_window_has_no_figure() {
    let h = Harness::new();
    let mut e = entry(&h, 45.0 * 3600.0, -43 * 3600);
    e.last_error = Some("http-429".into());
    e.consecutive_failures = 40;
    let out = render(&h, &e);
    assert_eq!(out[0], "last read 1d ago (http-429)");
    assert!(out[1].starts_with("├ 5h:       ?   reset  ") && !out[1].contains("19%"));
    assert!(out[2].starts_with("├ 7d:     22%   resets "));
    assert!(out[3].starts_with("└ Fable:   0%   resets "));
    assert!(!out[1].contains("in 0m"));
    assert!(out[1..].iter().all(|r| !r.contains("ago")));
}

#[test]
fn failed_fetch_heads_a_reading_the_engine_still_trusts() {
    let h = Harness::new();
    let mut e = entry(&h, 90.0 * 60.0, 3 * 3600);
    e.last_error = Some("http-429".into());
    e.consecutive_failures = 3;
    e.trust_extended = true;
    assert!(e.decision_value().is_some());
    assert_eq!(render(&h, &e)[0], "last read 1h ago (http-429)");
}

#[test]
fn failure_is_worded_as_the_unavailable_line_words_it() {
    let h = Harness::new();
    let mut e = entry(&h, 600.0, 3 * 3600);
    e.last_error = Some("tls-cert".into());
    e.consecutive_failures = 1;
    assert!(render(&h, &e)[0].starts_with("last read 10m ago (the TLS certificate was refused"));
}

#[test]
fn reading_too_old_to_decide_on_is_headed_without_a_failure() {
    let h = Harness::new();
    let e = entry(&h, 3.0 * 3600.0, 3 * 3600);
    assert!(e.decision_value().is_none());
    let out = render(&h, &e);
    assert_eq!(out[0], "last read 3h ago");
    assert!(out[1..].iter().all(|r| !r.contains("ago")));
}

#[test]
fn reading_waiting_for_its_poll_keeps_the_note_on_its_last_row() {
    let h = Harness::new();
    let mut e = entry(&h, 8.0 * 60.0, 3 * 3600);
    e.trust_extended = true;
    let out = render(&h, &e);
    let heads: Vec<String> = out.iter().map(|l| l.chars().take(4).collect()).collect();
    assert_eq!(heads, ["├ 5h", "├ 7d", "└ Fa"]);
    assert!(out[2].ends_with(" · 8m ago"));
    assert!(out[..2].iter().all(|l| !l.contains("ago")));
}

#[test]
fn fresh_reading_has_no_age() {
    let h = Harness::new();
    let out = render(&h, &entry(&h, 30.0, 3 * 3600));
    assert_eq!(out.len(), 3);
    assert!(out.iter().all(|l| !l.contains("ago")));
}

#[test]
fn sentinel_and_unavailable_entries() {
    let h = Harness::new();
    let now = epoch(h.env.clock.now());
    let relogin = UsageEntry {
        sentinel: Some(USAGE_RELOGIN_REQUIRED.into()),
        last_good: Some(json!({"five_hour": {"pct": 53.0}})),
        fetched_at: Some(now - 720.0),
        ..UsageEntry::default()
    };
    let out = usage_entry_lines(&h.env, &Printer::default(), &relogin, None, Some("3"));
    assert_eq!(
        out,
        vec![
            "re-login needed — refresh token dead; run: cswap login 3".to_owned(),
            "└ last seen 53% used · 12m ago".to_owned(),
        ]
    );
    let api_key = UsageEntry {
        sentinel: Some(USAGE_API_KEY.into()),
        ..relogin.clone()
    };
    assert_eq!(
        usage_entry_lines(&h.env, &Printer::default(), &api_key, None, None),
        vec!["API key (no quota)"]
    );
    let failing = UsageEntry {
        last_error: Some("setup-token".into()),
        ..UsageEntry::default()
    };
    let out = usage_entry_lines(
        &h.env,
        &Printer::default(),
        &failing,
        Some(now + 86400.0),
        None,
    );
    assert!(out[0].starts_with("usage unavailable (setup-tokens cannot read"));
    assert!(out[1].starts_with("└ login:       expires "), "{}", out[1]);
    assert!(out[1].ends_with("in 1d 0h"), "{}", out[1]);
}

#[test]
fn login_row_lines_up_with_the_usage_rows() {
    let h = Harness::new();
    let mut e = entry(&h, 30.0, 3 * 3600);
    e.last_good =
        Some(json!({"seven_day": {"pct": 18.0, "clock": "Nov 10 16:26", "countdown": "2d 23h"}}));
    let now = epoch(h.env.clock.now());
    let out = usage_entry_lines(&h.env, &Printer::default(), &e, Some(now - 5.0), None);
    assert_eq!(out[0], "├ 7d:     18%   resets Nov 10 16:26  in 2d 23h");
    assert!(out[1].starts_with("└ login:       expired "), "{out:?}");
    assert!(out[1].ends_with("re-login needed"));
}

// -- notes, markers, token status ------------------------------------------

#[test]
fn sentinel_note_appends_the_slot_only_to_relogin() {
    assert_eq!(
        sentinel_note(USAGE_RELOGIN_REQUIRED, None),
        "re-login needed — refresh token dead; run: cswap login"
    );
    assert_eq!(
        sentinel_note(USAGE_API_KEY, Some("2")),
        "API key (no quota)"
    );
    assert_eq!(sentinel_note("something new", None), "something new");
    assert_eq!(error_note("http-500"), "http-500");
}

#[test]
fn plan_marker_shows_label_staleness_and_lapse() {
    let h = Harness::new();
    let p = Printer::default();
    let now = epoch(h.env.clock.now());
    assert_eq!(plan_marker(&h.env, &p, None, now), "");
    let record = json!({"plan": {"tier": "default_claude_max_20x", "planDisplayName": "Ultra"}, "fetchedAt": now});
    assert_eq!(plan_marker(&h.env, &p, Some(&record), now), " · Ultra");
    let old = json!({"plan": {"tier": "default_claude_max_20x", "planDisplayName": "Ultra"},
                     "fetchedAt": now - 2.0 * 86400.0});
    assert_eq!(
        plan_marker(&h.env, &p, Some(&old), now),
        " · Ultra (2d ago)"
    );
    let lapsed = json!({"plan": {"tier": "default_claude_ai", "subscriptionStatus": "canceled"}, "fetchedAt": now});
    let coloured = Printer::default().forced();
    let marker = plan_marker(&h.env, &coloured, Some(&lapsed), now);
    assert!(marker.contains(
        &coloured.yellowed(&crate::subscription::plan_label(lapsed["plan"].as_object()).unwrap())
    ));
}

#[test]
fn token_status_is_relabelled_by_source() {
    let creds = json!({"claudeAiOauth": {"accessToken": "a", "refreshToken": "r"}}).to_string();
    assert_eq!(
        label_token_status("stored backup", &creds, now()).as_deref(),
        Some("stored backup: unknown expiry, refresh token yes")
    );
    assert_eq!(label_token_status("x", "sk-ant-api03-key", now()), None);
}

#[test]
fn fingerprint_head_keeps_the_prefix_and_twelve_hex_digits() {
    assert_eq!(
        fingerprint_head(Some("sha256:0123456789abcdef0123")),
        "sha256:0123456789ab"
    );
    assert_eq!(fingerprint_head(None), "");
}

#[test]
fn same_directory_sees_through_dot_dot_and_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    std::fs::create_dir_all(a.join("b")).unwrap();
    assert!(same_directory(&a, &a.join("b").join("..")));
    assert!(!same_directory(&a, &a.join("b")));
    #[cfg(unix)]
    {
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        assert!(same_directory(&a, &link));
    }
}

#[test]
fn last_seen_note_needs_a_measurement() {
    let h = Harness::new();
    assert_eq!(last_seen_note(&h.env, &UsageEntry::default()), None);
    let _unused: Map<String, Value> = Map::new();
}
