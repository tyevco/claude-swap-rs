//! The `best` strategy's choice (fallback accounts included), the `--model`
//! typo guard, the duplicate and lockstep warnings and the `list --json`
//! payload. Ports `test_switcher.py`'s `TestUsageAwareSwitch` (the
//! `_select_best_switchable` and `_warn_inert_models` cases; the strategy
//! cases run `switch`, slice 4), `TestDuplicateAccountDetection`,
//! `TestLockstepUsageDetection` and `test_api_key_accounts.py`'s
//! `TestStrategyBehaviour`. The fallback cases are new.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::switcher::AccountInfoRow;
use crate::switcher::select::UsageByAccount;
use crate::switcher::testkit::*;
use crate::usage_store::UsageEntry;

fn pct(p: f64) -> Option<Value> {
    Some(json!({"five_hour": {"pct": p}, "seven_day": {"pct": 0.0}}))
}

fn usage(pairs: &[(&str, Option<Value>)]) -> UsageByAccount {
    pairs
        .iter()
        .map(|(n, v)| ((*n).to_owned(), v.clone()))
        .collect()
}

fn best(h: &Harness, current: &str, u: &UsageByAccount) -> (Option<String>, String) {
    h.sw.select_best_switchable(Some(current), &[] as &[&str], Some(u))
        .unwrap()
}

fn fleet(n: i64) -> Harness {
    let h = Harness::new();
    h.fleet(n);
    h
}

#[test]
fn best_switches_to_more_headroom() {
    let h = fleet(3);
    let u = usage(&[("1", pct(80.0)), ("2", pct(50.0)), ("3", pct(20.0))]);
    assert_eq!(best(&h, "1", &u), (Some("3".into()), String::new()));
}

#[test]
fn best_ties_resolve_to_the_earliest_slot_and_to_staying() {
    let h = fleet(3);
    let u = usage(&[("1", pct(80.0)), ("2", pct(20.0)), ("3", pct(20.0))]);
    assert_eq!(best(&h, "1", &u).0.as_deref(), Some("2"));
    let u = usage(&[("1", pct(20.0)), ("2", pct(20.0)), ("3", pct(20.0))]);
    assert_eq!(best(&h, "1", &u), (None, "stay".into()));
}

#[test]
fn best_stays_when_current_is_already_best() {
    let h = fleet(2);
    let u = usage(&[("1", pct(10.0)), ("2", pct(50.0))]);
    assert_eq!(best(&h, "1", &u), (None, "stay".into()));
}

#[test]
fn best_all_exhausted_stays_put() {
    let h = fleet(2);
    let u = usage(&[("1", pct(100.0)), ("2", pct(100.0))]);
    assert_eq!(best(&h, "1", &u), (None, "exhausted".into()));
}

#[test]
fn best_current_usage_unavailable_stays() {
    let h = fleet(2);
    let u = usage(&[("1", None), ("2", pct(10.0))]);
    assert_eq!(best(&h, "1", &u), (None, "current-unavailable".into()));
}

#[test]
fn best_no_candidate_usage_stays() {
    let h = fleet(2);
    let u = usage(&[("1", pct(50.0)), ("2", Some(json!("token expired")))]);
    assert_eq!(best(&h, "1", &u), (None, "no-comparison".into()));
}

#[test]
fn best_incomplete_comparison_stays() {
    let h = fleet(3);
    let u = usage(&[("1", pct(10.0)), ("2", pct(50.0)), ("3", None)]);
    assert_eq!(best(&h, "1", &u), (None, "incomplete-comparison".into()));
}

#[test]
fn best_with_no_other_account_is_none_and_skips_disabled_ones() {
    let h = fleet(2);
    h.sw.set_account_disabled("2", true).unwrap();
    let u = usage(&[("1", pct(90.0)), ("2", pct(0.0))]);
    assert_eq!(best(&h, "1", &u), (None, "none".into()));
}

#[test]
fn best_with_models_folds_scoped_into_the_comparison() {
    let h = fleet(2);
    let u = usage(&[
        (
            "1",
            Some(json!({"five_hour": {"pct": 10.0}, "scoped": [{"name": "fable", "pct": 95.0}]})),
        ),
        (
            "2",
            Some(json!({"five_hour": {"pct": 40.0}, "scoped": [{"name": "fable", "pct": 5.0}]})),
        ),
    ]);
    assert_eq!(best(&h, "1", &u).0, None);
    let with =
        h.sw.select_best_switchable(Some("1"), &["fable"], Some(&u))
            .unwrap();
    assert_eq!(with.0.as_deref(), Some("2"));
}

#[test]
fn best_does_not_jump_to_an_api_key_even_when_exhausted() {
    let h = fleet(1);
    h.sw.add_account_from_token("sk-ant-api03-k", None, None, false)
        .unwrap();
    let u = usage(&[("1", pct(100.0)), ("2", Some(json!("api key")))]);
    assert_eq!(best(&h, "1", &u), (None, "no-comparison".into()));
}

#[test]
fn best_collects_usage_when_none_is_given() {
    let h = fleet(2);
    h.make_live("account-1@example.test", 1);
    h.on_profile(|_| None);
    h.on_usage(|_, call| crate::oauth::UsageOutcome {
        usage: pct(if call.account_num == "1" { 90.0 } else { 10.0 }),
        ..Default::default()
    });
    let got =
        h.sw.select_best_switchable(Some("1"), &[] as &[&str], None)
            .unwrap();
    assert_eq!(got.0.as_deref(), Some("2"));
}

// -- fallback accounts --------------------------------------------------------

#[test]
fn fallback_slots_are_not_candidates_while_a_primary_helps() {
    let h = fleet(3);
    h.sw.set_account_fallback("3", true).unwrap();
    let u = usage(&[("1", pct(80.0)), ("2", pct(50.0)), ("3", pct(0.0))]);
    assert_eq!(best(&h, "1", &u).0.as_deref(), Some("2"));
}

#[test]
fn fallback_is_used_when_there_is_no_primary() {
    let h = fleet(2);
    h.sw.set_account_fallback("2", true).unwrap();
    let u = usage(&[("1", pct(95.0)), ("2", pct(0.0))]);
    assert_eq!(best(&h, "1", &u).0.as_deref(), Some("2"));
    // ...but still only onto strictly more headroom.
    let u = usage(&[("1", pct(10.0)), ("2", pct(50.0))]);
    assert_eq!(best(&h, "1", &u), (None, "stay".into()));
}

#[test]
fn fallback_is_used_when_every_primary_is_exhausted() {
    let h = fleet(3);
    h.sw.set_account_fallback("3", true).unwrap();
    let u = usage(&[("1", pct(100.0)), ("2", pct(100.0)), ("3", pct(30.0))]);
    assert_eq!(best(&h, "1", &u).0.as_deref(), Some("3"));
    // An exhausted fallback too: the primaries' verdict stands.
    let u = usage(&[("1", pct(100.0)), ("2", pct(100.0)), ("3", pct(100.0))]);
    assert_eq!(best(&h, "1", &u), (None, "exhausted".into()));
}

#[test]
fn fallback_is_used_when_staying_means_staying_over_the_line() {
    let h = fleet(3);
    h.sw.set_account_fallback("3", true).unwrap();
    // Current at 95 is over the default 90 line and the primary is worse.
    let u = usage(&[("1", pct(95.0)), ("2", pct(97.0)), ("3", pct(10.0))]);
    assert_eq!(best(&h, "1", &u).0.as_deref(), Some("3"));
}

#[test]
fn stay_under_the_line_does_not_reach_for_the_fallback() {
    let h = fleet(3);
    h.sw.set_account_fallback("3", true).unwrap();
    let u = usage(&[("1", pct(40.0)), ("2", pct(60.0)), ("3", pct(0.0))]);
    assert_eq!(best(&h, "1", &u), (None, "stay".into()));
}

#[test]
fn the_current_accounts_own_line_decides_over() {
    let h = fleet(3);
    h.sw.set_account_fallback("3", true).unwrap();
    h.sw.set_account_threshold("1", Some(&json!(50))).unwrap();
    let u = usage(&[("1", pct(60.0)), ("2", pct(70.0)), ("3", pct(10.0))]);
    assert_eq!(best(&h, "1", &u).0.as_deref(), Some("3"));
}

#[test]
fn leaving_a_fallback_takes_any_primary_with_headroom() {
    let h = fleet(3);
    h.sw.set_account_fallback("1", true).unwrap();
    // The fallback has more headroom, yet a primary with room wins: most
    // headroom first.
    let u = usage(&[("1", pct(5.0)), ("2", pct(80.0)), ("3", pct(60.0))]);
    assert_eq!(best(&h, "1", &u), (Some("3".into()), String::new()));
}

#[test]
fn leaving_a_fallback_needs_a_primary_with_room() {
    let h = fleet(2);
    h.sw.set_account_fallback("1", true).unwrap();
    let u = usage(&[("1", pct(5.0)), ("2", pct(100.0))]);
    assert_eq!(best(&h, "1", &u), (None, "stay".into()));
    // Unknown current usage does not hold the rotation on the fallback.
    let u = usage(&[("1", None), ("2", pct(50.0))]);
    assert_eq!(best(&h, "1", &u).0.as_deref(), Some("2"));
}

#[test]
fn a_disabled_fallback_is_simply_disabled() {
    let h = fleet(2);
    h.sw.set_account_fallback("2", true).unwrap();
    h.sw.set_account_disabled("2", true).unwrap();
    let u = usage(&[("1", pct(100.0)), ("2", pct(0.0))]);
    assert_eq!(best(&h, "1", &u), (None, "none".into()));
}

// -- --model typo guard -------------------------------------------------------

#[test]
fn inert_model_names_warn_once_readable() {
    let h = fleet(2);
    let u = usage(&[
        (
            "1",
            Some(json!({"five_hour": {"pct": 1}, "scoped": [{"name": "Fable", "pct": 3}]})),
        ),
        ("2", pct(1.0)),
    ]);
    let mut warnings = Vec::new();
    h.sw.warn_inert_models(&u, &["fable", "fabel", "all"], true, &mut warnings);
    assert_eq!(
        warnings,
        vec!["model(s) fabel match no account's usage windows (typo?)"]
    );
    h.sw.warn_inert_models(&u, &["fabel"], false, &mut warnings);
    assert!(h.stdout().contains("fabel"));
    // An unreadable account could carry the window: no claim.
    let u = usage(&[("1", pct(1.0)), ("2", None)]);
    let mut none = Vec::new();
    h.sw.warn_inert_models(&u, &["fabel"], true, &mut none);
    assert!(none.is_empty());
}

// -- duplicate and lockstep warnings --------------------------------------------

fn info(n: i64, creds: &[&str]) -> Vec<AccountInfoRow> {
    (1..=n)
        .map(|i| AccountInfoRow {
            number: i,
            email: format!("account{i}@example.com"),
            is_active: i == 1,
            credentials: creds[(i - 1) as usize].into(),
            ..Default::default()
        })
        .collect()
}

#[test]
fn duplicate_warnings() {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    h.write_sequence(&data);
    let same = r#"{"claudeAiOauth": {"accessToken": "sk", "refreshToken": "rt-shared"}}"#;
    let w =
        h.sw.duplicate_account_warnings(&info(2, &[same, same]))
            .unwrap();
    assert_eq!(w.len(), 1);
    assert!(w[0].contains("Account-1 and Account-2"));

    data["accounts"]["2"]["uuid"] = json!("uuid-1");
    h.write_sequence(&data);
    let w =
        h.sw.duplicate_account_warnings(&info(2, &["creds-a", "creds-b"]))
            .unwrap();
    assert_eq!(w.len(), 1);
    assert!(w[0].contains("both authenticate"));

    data["accounts"]["1"]["uuid"] = json!("");
    data["accounts"]["2"]["uuid"] = json!("");
    h.write_sequence(&data);
    assert!(
        h.sw.duplicate_account_warnings(&info(2, &["a", "b"]))
            .unwrap()
            .is_empty()
    );
}

fn entry(h5: f64, h5_reset: Option<&str>, d7: f64, d7_reset: Option<&str>) -> UsageEntry {
    let mut five = json!({"pct": h5});
    if let Some(r) = h5_reset {
        five["resets_at"] = json!(r);
    }
    let mut seven = json!({"pct": d7});
    if let Some(r) = d7_reset {
        seven["resets_at"] = json!(r);
    }
    UsageEntry {
        last_good: Some(json!({"five_hour": five, "seven_day": seven})),
        fetched_at: Some(0.0),
        age_s: Some(0.0),
        ..Default::default()
    }
}

fn lockstep(a: UsageEntry, b: UsageEntry) -> Vec<String> {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    let entries: BTreeMap<String, UsageEntry> = [("1".into(), a), ("2".into(), b)].into();
    h.sw.lockstep_usage_warnings(&info(2, &["c1", "c2"]), &entries)
}

#[test]
fn lockstep_warnings() {
    let r5 = Some("2026-07-10T12:00:00Z");
    let r7 = Some("2026-07-14T00:00:00Z");
    let w = lockstep(entry(25.0, r5, 60.0, r7), entry(25.0, r5, 60.0, r7));
    assert_eq!(w.len(), 1);
    assert!(w[0].contains("Account-1 and Account-2") && w[0].contains("may be the same account"));
    // Sub-second jitter on one shared boundary is still the same window.
    let w = lockstep(
        entry(25.0, Some("2026-07-10T12:00:00.129393Z"), 60.0, r7),
        entry(25.0, Some("2026-07-10T12:00:00.340384Z"), 60.0, r7),
    );
    assert_eq!(w.len(), 1);
    assert!(
        lockstep(
            entry(25.0, r5, 60.0, r7),
            entry(25.0, Some("2026-07-10T12:01:00Z"), 60.0, r7)
        )
        .is_empty()
    );
    assert!(lockstep(entry(0.0, None, 0.0, None), entry(0.0, None, 0.0, None)).is_empty());
    let sentinel = UsageEntry {
        sentinel: Some("api key".into()),
        ..Default::default()
    };
    assert!(lockstep(sentinel.clone(), sentinel).is_empty());
}

#[test]
fn list_payload_carries_rows_and_additive_warnings() {
    let h = Harness::new();
    h.fleet(2);
    h.sw.set_account_fallback("2", true).unwrap();
    let r5 = Some("2026-07-10T12:00:00Z");
    let r7 = Some("2026-07-14T00:00:00Z");
    let entries: BTreeMap<String, UsageEntry> = [
        ("1".into(), entry(25.0, r5, 60.0, r7)),
        ("2".into(), entry(25.0, r5, 60.0, r7)),
    ]
    .into();
    let payload =
        h.sw.build_list_payload(&info(2, &["c1", "c2"]), &entries, None)
            .unwrap();
    assert_eq!(payload["schemaVersion"], 1);
    assert_eq!(payload["activeAccountNumber"], 1);
    assert_eq!(payload["accounts"][1]["fallback"], true);
    assert_eq!(payload["accounts"][0]["usageStatus"], "ok");
    assert_eq!(
        payload["lockstepUsageWarnings"].as_array().unwrap().len(),
        1
    );
    assert!(payload.get("duplicateAccountWarnings").is_none());
    assert!(payload.get("unclaimedCredentials").is_none());
}
