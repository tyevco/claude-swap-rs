use super::*;
use crate::Platform;

const H: f64 = 3600.0;
const DAY: f64 = 86400.0;
/// A fixed "now", and the local midnight the tests pretend it falls after.
const NOW: f64 = 1_800_000_000.0;
const DAY_START: f64 = NOW - 10.0 * H;

fn rec(ts: f64, from: Option<&str>, to: &str, to_fallback: bool, trigger: &str) -> SwitchRecord {
    SwitchRecord {
        ts,
        from: from.map(str::to_owned),
        from_email: from.map(|n| format!("u{n}@example.com")),
        to: to.into(),
        to_email: format!("u{to}@example.com"),
        trigger: trigger.into(),
        from_fallback: from == Some("3"),
        to_fallback,
        detail: None,
    }
}

fn report(records: &[SwitchRecord], active_fallback: Option<&str>) -> FallbackReport {
    compute(ReportInput {
        records,
        now: NOW,
        day_start: DAY_START,
        active_fallback,
        reset_at: None,
    })
}

#[test]
fn no_history_and_no_fallback_is_all_zero() {
    let r = report(&[], None);
    assert!(!r.active);
    assert_eq!(r.since, None);
    assert_eq!(r.last7d_seconds, 0.0);
    assert_eq!(r.entries7d, 0);
    assert_eq!(r.last_entry, None);
}

#[test]
fn an_open_stint_counts_to_now_while_on_fallback() {
    let records = [rec(NOW - 2.0 * H, Some("1"), "3", true, "proactive")];
    let r = report(&records, Some("3"));
    assert!(r.active);
    assert_eq!(r.since, Some(NOW - 2.0 * H));
    assert_eq!(r.current_stint_seconds(NOW), Some(2.0 * H));
    assert_eq!(r.today_seconds, 2.0 * H);
    assert_eq!(r.last7d_seconds, 2.0 * H);
    assert_eq!(r.entries7d, 1);
    assert_eq!(r.last_entry.unwrap().trigger, "proactive");
}

#[test]
fn closed_stints_sum_and_clip_to_each_window() {
    let records = [
        // 8 days ago, 3h: outside the week.
        rec(NOW - 8.0 * DAY, Some("1"), "3", true, "at-limit"),
        rec(
            NOW - 8.0 * DAY + 3.0 * H,
            Some("3"),
            "1",
            false,
            "fallback-return",
        ),
        // Straddles the week's edge: 1h inside.
        rec(NOW - 7.0 * DAY - H, Some("1"), "3", true, "proactive"),
        rec(
            NOW - 7.0 * DAY + H,
            Some("3"),
            "2",
            false,
            "fallback-return",
        ),
        // Yesterday into today: 1h before midnight, 2h after.
        rec(DAY_START - H, Some("2"), "3", true, "proactive"),
        rec(
            DAY_START + 2.0 * H,
            Some("3"),
            "1",
            false,
            "fallback-return",
        ),
        // A manual primary-to-primary move is not an entry.
        rec(DAY_START + 3.0 * H, Some("1"), "2", false, "manual"),
    ];
    let r = report(&records, None);
    assert!(!r.active);
    assert_eq!(r.since, None);
    assert_eq!(r.today_seconds, 2.0 * H);
    assert_eq!(r.last7d_seconds, H + 3.0 * H);
    // Entries counted by when they began: the straddling one began outside.
    assert_eq!(r.entries7d, 1);
    assert_eq!(r.since_reset_seconds, 3.0 * H + 2.0 * H + 3.0 * H);
    assert_eq!(r.entries_since_reset, 3);
    assert_eq!(r.last_entry.unwrap().ts, DAY_START - H);
}

#[test]
fn fallback_to_fallback_continues_one_stint() {
    let records = [
        rec(NOW - 3.0 * H, Some("1"), "3", true, "proactive"),
        rec(NOW - 2.0 * H, Some("3"), "4", true, "at-limit"),
    ];
    let r = report(&records, Some("4"));
    assert_eq!(r.since, Some(NOW - 3.0 * H));
    assert_eq!(r.entries7d, 1);
    assert_eq!(r.last7d_seconds, 3.0 * H);
}

#[test]
fn an_open_stint_left_outside_cswap_is_not_counted() {
    let records = [rec(NOW - 2.0 * H, Some("1"), "3", true, "proactive")];
    let r = report(&records, None);
    assert!(!r.active);
    assert_eq!(r.last7d_seconds, 0.0);
    // The entry itself still happened.
    assert_eq!(r.entries7d, 1);
}

#[test]
fn on_fallback_without_a_recorded_entry_has_no_since() {
    let records = [rec(NOW - 2.0 * H, Some("3"), "1", false, "fallback-return")];
    let r = report(&records, Some("3"));
    assert!(r.active);
    assert_eq!(r.since, None);
    assert_eq!(r.current_stint_seconds(NOW), None);
    assert_eq!(r.last7d_seconds, 0.0);
}

#[test]
fn the_reset_bounds_the_since_reset_totals() {
    let records = [
        rec(NOW - 5.0 * H, Some("1"), "3", true, "proactive"),
        rec(NOW - 4.0 * H, Some("3"), "1", false, "fallback-return"),
        rec(NOW - 2.0 * H, Some("1"), "3", true, "at-limit"),
    ];
    let r = compute(ReportInput {
        records: &records,
        now: NOW,
        day_start: DAY_START,
        active_fallback: Some("3"),
        reset_at: Some(NOW - 3.0 * H),
    });
    assert_eq!(r.since_reset_seconds, 2.0 * H);
    assert_eq!(r.entries_since_reset, 1);
    assert_eq!(r.last7d_seconds, 3.0 * H);
}

#[test]
fn future_records_are_ignored() {
    let records = [rec(NOW + H, Some("1"), "3", true, "proactive")];
    let r = report(&records, Some("3"));
    assert_eq!(r.since, None);
    assert_eq!(r.entries7d, 0);
}

#[test]
fn summary_and_report_json_shapes() {
    let mut records = vec![rec(NOW - 2.0 * H, Some("1"), "3", true, "proactive")];
    records[0].detail = Some("#1 5h 96% (line 90%)".into());
    let r = report(&records, Some("3"));
    let summary = summary_json(&r);
    assert_eq!(
        summary,
        json!({
            "active": true,
            "since": timestamp(NOW - 2.0 * H).unwrap(),
            "last7dSeconds": 7200,
            "entries7d": 1,
        })
    );
    let full = report_json(&r, NOW, &["3".into()]);
    assert_eq!(full["schemaVersion"], 1);
    assert_eq!(full["activeAccountNumber"], 3);
    assert_eq!(full["currentStintSeconds"], 7200);
    assert_eq!(full["todaySeconds"], 7200);
    assert_eq!(full["resetAt"], Value::Null);
    assert_eq!(full["lastEntry"]["from"], 1);
    assert_eq!(full["lastEntry"]["to"], 3);
    assert_eq!(full["lastEntry"]["trigger"], "proactive");
    assert_eq!(full["lastEntry"]["detail"], "#1 5h 96% (line 90%)");
    assert_eq!(full["fallbackAccounts"], json!([3]));
    let idle = summary_json(&report(&[], None));
    assert_eq!(idle["since"], Value::Null);
    assert_eq!(idle["active"], false);
}

#[test]
fn append_keeps_the_last_records_and_skips_bad_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux);
    let root = tmp.path().join("backup");
    assert!(read(&root).is_empty());
    append(&env, &root, &rec(1.0, None, "1", false, "manual")).unwrap();
    // A torn or foreign line does not lose the rest.
    let path = history_path(&root);
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("{not json\n");
    std::fs::write(&path, text).unwrap();
    append(&env, &root, &rec(2.0, Some("1"), "3", true, "proactive")).unwrap();
    let got = read(&root);
    assert_eq!(got.len(), 2);
    assert_eq!(got[1].to, "3");
    assert!(got[1].to_fallback);
    // `detail` is left out when absent.
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("detail"));
    assert!(!raw.contains("not json"));
}

#[test]
fn append_caps_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux);
    let root = tmp.path().join("backup");
    let mut text = String::new();
    for i in 0..MAX_RECORDS {
        text.push_str(&serde_json::to_string(&rec(i as f64, None, "1", false, "manual")).unwrap());
        text.push('\n');
    }
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(history_path(&root), text).unwrap();
    append(&env, &root, &rec(1e9, None, "2", false, "manual")).unwrap();
    let got = read(&root);
    assert_eq!(got.len(), MAX_RECORDS);
    assert_eq!(got[0].ts, 1.0);
    assert_eq!(got.last().unwrap().to, "2");
}

#[test]
fn reset_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux);
    let root = tmp.path().join("backup");
    assert_eq!(reset_at(&root), None);
    reset(&env, &root, 1234.5).unwrap();
    assert_eq!(reset_at(&root), Some(1234.5));
}

#[test]
fn local_day_start_is_a_local_midnight_before_now() {
    use chrono::{Local, TimeZone, Timelike};
    let start = local_day_start(NOW);
    assert!(start <= NOW && NOW - start < DAY + H);
    let local = Local.timestamp_opt(start as i64, 0).unwrap();
    assert_eq!(local.minute(), 0);
    assert!(local.hour() < 4);
}
