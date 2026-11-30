//! `tests/test_priority_strategy.py`: optional priority tiers, strict landing,
//! and a complete multi-tick rotation.
//!
//! Not ported: `TestPriorityCli` (the `cswap priority` command belongs to the
//! CLI crate, not yet wired).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::autoswitch::testkit::{EngineHarness, U, entry_for, iso_at};
use crate::autoswitch::{EventKind, TickOutcome};
use crate::models::{AccountPolicy, normalize_account_priority};
use crate::settings::AutoSwitchSettings;
use crate::switcher::Switcher;
use crate::usage_store::UsageEntry;

type Values = BTreeMap<String, Value>;

fn fleet(edit: impl FnOnce(&mut AutoSwitchSettings)) -> EngineHarness {
    let h = EngineHarness::with(|s| {
        s.strategy = "priority-consume-first".into();
        s.threshold = 90.0;
        s.weekly_threshold = Some(99.9);
        s.cooldown_seconds = 0.0;
        edit(s);
    });
    for num in 1..=4 {
        h.seed(num, &format!("account-{num}@example.test"));
    }
    h.make_live("account-1@example.test", 1);
    set_priority(&h, "1", 100);
    set_priority(&h, "2", 100);
    h
}

fn set_priority(h: &EngineHarness, num: &str, p: i64) {
    h.sw.set_account_priority(num, Some(&json!(p))).unwrap();
}

fn set_threshold(h: &EngineHarness, num: &str, t: f64) {
    h.sw.set_account_threshold(num, Some(&json!(t))).unwrap();
}

/// Fallback 4 resets soonest, then 3, then the preferred tier 1 and 2.
fn usage(h: &EngineHarness, pcts: [f64; 4], weekly: [f64; 4]) -> Values {
    let now = h.now();
    [4.0, 5.0, 3.0, 2.0]
        .iter()
        .enumerate()
        .map(|(i, days)| {
            (
                (i + 1).to_string(),
                json!({
                    "five_hour": {"pct": pcts[i]},
                    "seven_day": {"pct": weekly[i], "resets_at": iso_at(now + days * 86400.0)},
                }),
            )
        })
        .collect()
}

fn default_usage(h: &EngineHarness) -> Values {
    usage(h, [10.0; 4], [60.0, 70.0, 50.0, 40.0])
}

fn pcts(h: &EngineHarness, pcts: [f64; 4]) -> Values {
    usage(h, pcts, [60.0, 70.0, 50.0, 40.0])
}

fn us(values: &Values) -> Vec<(&str, U)> {
    values
        .iter()
        .map(|(n, v)| {
            (
                n.as_str(),
                if v.is_null() {
                    U::None
                } else {
                    U::val(v.clone())
                },
            )
        })
        .collect()
}

fn tick(h: &EngineHarness, values: &Values) -> TickOutcome {
    h.tick_with_usage(&us(values))
}

fn entries(h: &EngineHarness, values: &Values) -> BTreeMap<String, UsageEntry> {
    let now = h.now();
    values
        .iter()
        .map(|(n, v)| {
            let u = if v.is_null() {
                U::None
            } else {
                U::val(v.clone())
            };
            (n.clone(), entry_for(&u, now))
        })
        .collect()
}

/// A reading ten minutes old the store still trusts.
fn stale(h: &EngineHarness, value: &Value) -> UsageEntry {
    UsageEntry {
        last_good: Some(value.clone()),
        fetched_at: Some(h.now() - 600.0),
        age_s: Some(600.0),
        trust_extended: true,
        ..Default::default()
    }
}

fn five(values: &mut Values, num: &str, pct: f64) {
    values.get_mut(num).unwrap()["five_hour"]["pct"] = json!(pct);
}

fn has_switch(h: &EngineHarness) -> bool {
    h.kinds().contains(&"switch")
}

fn first_switch(h: &EngineHarness) -> (String, Option<Value>, bool) {
    h.events()
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::Switch {
                trigger,
                to,
                dry_run,
                ..
            } => Some((trigger, to, dry_run)),
            _ => None,
        })
        .unwrap()
}

/// Count freshen calls, answering `ok`.
fn freshen_ok(h: &EngineHarness) -> Arc<Mutex<Vec<(String, String)>>> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let c = calls.clone();
    h.engine.hooks.set_freshen(Some(Arc::new(move |n, e| {
        c.lock().unwrap().push((n.to_owned(), e.to_owned()));
        "ok"
    })));
    calls
}

/// Serve `initial` for the first `n_initial` entry reads (the collection,
/// Python's patched `_collect_scheduled_usage`), `fresh` afterwards.
fn serve_phases(
    h: &EngineHarness,
    initial: BTreeMap<String, UsageEntry>,
    fresh: BTreeMap<String, UsageEntry>,
    n_initial: usize,
) {
    let calls = AtomicUsize::new(0);
    h.engine.hooks.set_entries(Some(Arc::new(move |_, _, _| {
        if calls.fetch_add(1, Ordering::SeqCst) < n_initial {
            Ok(initial.clone())
        } else {
            Ok(fresh.clone())
        }
    })));
}

#[test]
fn complete_rotation_and_immediate_return_after_reset() {
    let h = fleet(|_| {});
    let mut values = default_usage(&h);
    assert_eq!(tick(&h, &values), TickOutcome::NoAction);
    five(&mut values, "1", 90.0);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    five(&mut values, "2", 90.0);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(4)); // earliest weekly reset in the lower tier
    five(&mut values, "4", 90.0);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
    // A preferred account recovers while 3 still has plenty of room.
    five(&mut values, "2", 0.0);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    for _ in 0..4 {
        h.advance(60.0);
        assert_eq!(tick(&h, &values), TickOutcome::NoAction);
    }
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn return_to_the_account_just_left_is_not_barred() {
    let h = fleet(|_| {});
    let mut values = pcts(&h, [90.0, 90.0, 30.0, 90.0]);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
    five(&mut values, "1", 0.0);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn no_above_threshold_escape_even_at_the_hard_limit() {
    for active_pct in [90.0, 100.0] {
        let h = fleet(|_| {});
        let values = pcts(&h, [active_pct, 90.0, 95.0, 99.0]);
        assert_eq!(tick(&h, &values), TickOutcome::Blocked);
        assert_eq!(h.active_number(), Some(1));
        assert!(!has_switch(&h));
    }
}

#[test]
fn failover_also_obeys_the_cutoffs() {
    let h = fleet(|s| s.unhealthy_ticks = 1);
    let mut values = pcts(&h, [0.0, 90.0, 95.0, 99.0]);
    values.insert("1".into(), Value::Null);
    assert_eq!(tick(&h, &values), TickOutcome::Blocked);
    five(&mut values, "3", 89.9);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn multiple_priority_tiers_and_near_line_target() {
    let h = fleet(|_| {});
    set_priority(&h, "2", 50);
    let values = pcts(&h, [90.0, 89.9, 0.0, 0.0]);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    // No percentage hysteresis can overrule the highest usable tier.
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn weekly_exhausted_primary_and_fallback_are_skipped() {
    let h = fleet(|_| {});
    let values = usage(&h, [90.0, 0.0, 0.0, 0.0], [60.0, 100.0, 99.8, 100.0]);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn weekly_line_alone_switches_with_zero_five_hour_usage() {
    for (weekly_line, pct) in [(95.0, 95.0), (99.9, 99.9), (99.9, 100.0)] {
        let h = fleet(|s| s.weekly_threshold = Some(weekly_line));
        let values = usage(&h, [0.0; 4], [pct, 70.0, 50.0, 40.0]);
        assert_eq!(
            tick(&h, &values),
            TickOutcome::Switched,
            "{weekly_line} {pct}"
        );
        assert_eq!(h.active_number(), Some(2));
    }
}

#[test]
fn custom_weekly_and_per_account_thresholds_are_respected() {
    let h = fleet(|s| s.weekly_threshold = Some(95.0));
    set_threshold(&h, "2", 80.0);
    let values = usage(&h, [90.0, 80.0, 0.0, 0.0], [50.0, 50.0, 94.0, 95.0]);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn model_weekly_exhaustion_blocks_high_priority() {
    let h = fleet(|s| s.model = Some("Fable".into()));
    let mut values = pcts(&h, [90.0, 0.0, 0.0, 0.0]);
    values.get_mut("2").unwrap()["scoped"] = json!([{"name": "Fable", "pct": 100}]);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(4));
}

#[test]
fn priority_does_not_bypass_account_eligibility() {
    for excluded in ["disabled", "quarantined", "unknown"] {
        let h = fleet(|_| {});
        let mut values = pcts(&h, [90.0, 0.0, 0.0, 0.0]);
        match excluded {
            "disabled" => h.sw.set_account_disabled("2", true).unwrap(),
            "quarantined" => h
                .engine
                .quarantine("2", "account-2@example.test", "invalid_grant")
                .unwrap(),
            _ => {
                values.insert("2".into(), Value::Null);
            }
        }
        assert_eq!(tick(&h, &values), TickOutcome::Switched, "{excluded}");
        assert_eq!(h.active_number(), Some(4), "{excluded}");
    }
}

#[test]
fn equal_priority_and_reset_keep_the_active_account() {
    for known_reset in [true, false] {
        let h = fleet(|_| {});
        let mut values = default_usage(&h);
        let reset = iso_at(h.now() + 86400.0);
        for num in ["1", "2"] {
            let mut seven = json!({"pct": 30});
            if known_reset {
                seven["resets_at"] = json!(reset);
            }
            values.get_mut(num).unwrap()["seven_day"] = seven;
        }
        five(&mut values, "1", 89.0);
        five(&mut values, "2", 0.0);
        for _ in 0..3 {
            assert_eq!(tick(&h, &values), TickOutcome::NoAction);
            h.advance(60.0);
        }
        assert_eq!(h.active_number(), Some(1));
    }
}

#[test]
fn known_reset_wins_unknown_only_within_the_same_tier() {
    let h = fleet(|_| {});
    let mut values = default_usage(&h);
    values.get_mut("1").unwrap()["seven_day"]
        .as_object_mut()
        .unwrap()
        .remove("resets_at");
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    // An unknown reset on a higher tier still beats known lower-tier resets.
    set_priority(&h, "1", 200);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn cooldown_then_recovery_and_hard_limit_bypass() {
    let h = fleet(|s| s.cooldown_seconds = 300.0);
    let mut values = pcts(&h, [90.0, 90.0, 20.0, 20.0]);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(4));
    five(&mut values, "1", 0.0);
    assert_eq!(tick(&h, &values), TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(4));
    h.advance(301.0);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
    five(&mut values, "1", 100.0);
    assert_eq!(tick(&h, &values), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(4));
}

#[test]
fn pre_switch_refresh_can_veto_the_provisional_priority_target() {
    let h = fleet(|_| {});
    set_priority(&h, "2", 200);
    let initial = entries(&h, &default_usage(&h));
    let fresh = entries(&h, &pcts(&h, [10.0, 90.0, 10.0, 10.0]));
    // The collection reads the store, then the active's plan: two reads.
    serve_phases(&h, initial, fresh, 2);
    assert_eq!(h.engine.tick(), TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn stale_priority_target_never_activates() {
    for (active_pct, expected) in [(10.0, TickOutcome::NoAction), (100.0, TickOutcome::Blocked)] {
        let h = fleet(|_| {});
        set_priority(&h, "2", 200);
        let values = pcts(&h, [active_pct, 10.0, 90.0, 90.0]);
        let mut e = entries(&h, &values);
        e.insert("2".into(), stale(&h, &values["2"]));
        assert_eq!(h.tick_with_entries(e), expected);
        assert_eq!(h.active_number(), Some(1));
        assert!(h.reasons().iter().any(|r| r == "stale-usage"));
    }
}

#[test]
fn required_priority_move_skips_stale_targets() {
    for departure in [
        "five-hour",
        "hard-limit",
        "weekly",
        "override",
        "model",
        "failover",
    ] {
        for (stale_targets, expected_target) in [(&["2"][..], 4), (&["2", "4"][..], 3)] {
            let h = fleet(|s| {
                s.unhealthy_ticks = 1;
                s.model = Some("Fable".into());
            });
            set_priority(&h, "2", 200);
            let mut values = pcts(&h, [0.0, 10.0, 30.0, 40.0]);
            match departure {
                "five-hour" => five(&mut values, "1", 90.0),
                "hard-limit" => five(&mut values, "1", 100.0),
                "weekly" => values.get_mut("1").unwrap()["seven_day"]["pct"] = json!(99.9),
                "override" => {
                    set_threshold(&h, "1", 80.0);
                    five(&mut values, "1", 80.0);
                }
                "model" => {
                    values.get_mut("1").unwrap()["scoped"] =
                        json!([{"name": "Fable", "pct": 99.9}]);
                }
                _ => {
                    values.insert("1".into(), Value::Null);
                }
            }
            let mut e = entries(&h, &values);
            for num in stale_targets {
                e.insert((*num).into(), stale(&h, &values[*num]));
            }
            let calls = freshen_ok(&h);
            assert_eq!(
                h.tick_with_entries(e),
                TickOutcome::Switched,
                "{departure} {stale_targets:?}"
            );
            assert_eq!(h.active_number(), Some(expected_target));
            assert_eq!(
                *calls.lock().unwrap(),
                vec![(
                    expected_target.to_string(),
                    format!("account-{expected_target}@example.test")
                )]
            );
            let want = match departure {
                "failover" => "failover",
                "hard-limit" => "at-limit",
                _ => "proactive",
            };
            assert_eq!(first_switch(&h).0, want, "{departure}");
        }
    }
}

#[test]
fn opportunistic_priority_move_holds_for_stale_top_target() {
    let h = fleet(|_| {});
    set_priority(&h, "2", 300);
    set_priority(&h, "3", 200);
    let values = default_usage(&h);
    let mut e = entries(&h, &values);
    e.insert("2".into(), stale(&h, &values["2"]));
    let calls = freshen_ok(&h);
    assert_eq!(h.tick_with_entries(e), TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert!(calls.lock().unwrap().is_empty());
    assert!(!has_switch(&h));
    assert!(h.reasons().iter().any(|r| r == "stale-usage"));
}

#[test]
fn stale_target_skip_uses_refreshed_active_eligibility() {
    for (initial_pct, fresh_pct, expected) in [
        (Some(10.0), 90.0, TickOutcome::Switched),
        (Some(90.0), 10.0, TickOutcome::NoAction),
        (None, 10.0, TickOutcome::NoAction),
    ] {
        let h = fleet(|s| s.unhealthy_ticks = 1);
        set_priority(&h, "2", 200);
        let mut initial = default_usage(&h);
        match initial_pct {
            None => {
                initial.insert("1".into(), Value::Null);
            }
            Some(p) => five(&mut initial, "1", p),
        }
        let fresh_values = pcts(&h, [fresh_pct, 10.0, 10.0, 10.0]);
        let mut fresh = entries(&h, &fresh_values);
        fresh.insert("2".into(), stale(&h, &fresh_values["2"]));
        // An active near its line or unreadable escalates the collection:
        // a third read Python's patched collection never made.
        let n_initial = if initial_pct == Some(10.0) { 2 } else { 3 };
        serve_phases(&h, entries(&h, &initial), fresh, n_initial);
        freshen_ok(&h);
        assert_eq!(h.engine.tick(), expected, "{initial_pct:?}");
        let want = if expected == TickOutcome::Switched {
            4
        } else {
            1
        };
        assert_eq!(h.active_number(), Some(want));
    }
}

#[test]
fn required_priority_move_skips_stale_targets_in_dry_run() {
    let mut h = fleet(|_| {});
    h.rebuild(true);
    set_priority(&h, "2", 200);
    let values = pcts(&h, [100.0, 10.0, 30.0, 40.0]);
    let mut e = entries(&h, &values);
    for num in ["2", "4"] {
        e.insert(num.into(), stale(&h, &values[num]));
    }
    let before = h.base.sequence_bytes();
    let calls = freshen_ok(&h);
    assert_eq!(h.tick_with_entries(e), TickOutcome::Switched);
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(h.base.sequence_bytes(), before);
    assert!(!h.engine.state_path.exists());
    let (_, to, dry_run) = first_switch(&h);
    assert!(dry_run);
    assert_eq!(to.unwrap()["number"], 3);
}

#[test]
fn dry_run_reports_without_changing_login_or_state() {
    let mut h = fleet(|_| {});
    h.rebuild(true);
    let before = h.base.sequence_bytes();
    let calls = freshen_ok(&h);
    assert_eq!(
        tick(&h, &pcts(&h, [90.0, 90.0, 10.0, 10.0])),
        TickOutcome::Switched
    );
    assert!(calls.lock().unwrap().is_empty(), "must not refresh");
    assert_eq!(h.base.sequence_bytes(), before);
    assert!(!h.engine.state_path.exists());
    assert!(first_switch(&h).2);
}

#[test]
fn existing_strategies_ignore_configured_priorities() {
    for (strategy, target) in [("best", 3), ("consume-first", 4)] {
        let h = fleet(|s| s.strategy = strategy.into());
        let values = usage(&h, [95.0, 70.0, 0.0, 20.0], [50.0, 50.0, 0.0, 30.0]);
        assert_eq!(tick(&h, &values), TickOutcome::Switched, "{strategy}");
        assert_eq!(h.active_number(), Some(target), "{strategy}");
    }
}

#[test]
fn priority_validation_and_corrupt_read_fallback() {
    let invalid = [
        json!(true),
        json!(1.0),
        json!(-1),
        json!(1001),
        Value::Null,
        json!([]),
        json!({}),
        json!("bad"),
        json!("9".repeat(5000)),
    ];
    for value in invalid {
        assert!(normalize_account_priority(&value).is_err(), "{value}");
        let data = json!({"accounts": {"1": {"priority": value, "threshold": 85}}});
        let policy = Switcher::policy_from_data(data.as_object().unwrap(), "1");
        assert_eq!(
            policy,
            AccountPolicy {
                threshold: Some(85.0),
                priority: 0
            }
        );
    }
}

#[test]
fn priority_strategy_uses_existing_configurable_cutoffs() {
    let tmp = tempfile::tempdir().unwrap();
    let env = crate::Env::sandbox(tmp.path(), crate::Platform::Linux);
    let root = tmp.path().join("root");
    for (k, v) in [
        ("autoswitch.strategy", "priority-consume-first"),
        ("autoswitch.threshold", "85"),
        ("autoswitch.weeklyThreshold", "99.9"),
    ] {
        crate::settings::set_setting(&env, &root, k, v).unwrap();
    }
    let settings = crate::settings::load_settings(&root);
    assert_eq!(settings.strategy, "priority-consume-first");
    assert_eq!(settings.threshold, 85.0);
    assert_eq!(settings.weekly_threshold, Some(99.9));
}
