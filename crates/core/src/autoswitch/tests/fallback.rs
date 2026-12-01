//! Fallback accounts in the engine, under every strategy.
//!
//! The fleet: accounts 1 and 2 are the primary "team", 3 is the fallback
//! account. A fallback account is admitted only when a move is forced and no
//! primary qualifies, before API-key accounts; an active fallback account is
//! left (`fallback-return`) once a primary lands with room, after the
//! cooldown.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::autoswitch::testkit::{EngineHarness, U, usage};
use crate::autoswitch::{EventKind, TickOutcome};
use crate::oauth::UsageOutcome;

const STRATEGIES: &[&str] = &[
    "best",
    "weekly-first",
    "consume-first",
    "priority-consume-first",
];

/// Accounts 1-2 primary, 3 fallback, `live` active.
fn fleet(strategy: &str, live: i64) -> EngineHarness {
    let h = EngineHarness::with(|s| s.strategy = strategy.into());
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.seed(3, "c@example.com");
    h.mark_fallback(3);
    let emails = ["a@example.com", "b@example.com", "c@example.com"];
    h.make_live(emails[(live - 1) as usize], live);
    h
}

fn last_switch(h: &EngineHarness) -> Option<(String, i64)> {
    h.switches().last().cloned()
}

#[test]
fn team_over_its_lines_lands_on_the_fallback() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 1);
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(95.0)),
            ("2", U::pct(96.0)),
            ("3", U::pct(10.0)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(h.active_number(), Some(3), "{strategy}");
        assert_eq!(last_switch(&h), Some(("proactive".into(), 3)), "{strategy}");
    }
}

#[test]
fn team_at_its_limit_escapes_to_the_fallback() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 1);
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(100.0)),
            ("2", U::pct(100.0)),
            ("3", U::pct(10.0)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(last_switch(&h), Some(("at-limit".into(), 3)), "{strategy}");
    }
}

#[test]
fn a_primary_that_qualifies_wins_over_the_fallback() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 1);
        // The fallback has more room, but a primary under its lines exists.
        let outcome =
            h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(40.0)), ("3", U::pct(0.0))]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(h.active_number(), Some(2), "{strategy}");
    }
}

#[test]
fn team_still_over_stays_on_the_fallback() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 3);
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(95.0)),
            ("2", U::pct(96.0)),
            ("3", U::pct(20.0)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::NoAction,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(h.reasons(), vec!["staying-on-fallback"], "{strategy}");
        assert!(h.switches().is_empty(), "{strategy}");
    }
}

#[test]
fn a_primary_without_hysteresis_room_is_not_a_return() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 3);
        // 85% under a 90 line: under it, but short of the 10-point margin.
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(85.0)),
            ("2", U::pct(95.0)),
            ("3", U::pct(20.0)),
        ]);
        assert_eq!(outcome, TickOutcome::NoAction, "{strategy}");
        assert_eq!(h.reasons(), vec!["staying-on-fallback"], "{strategy}");
    }
}

/// Accounts 1-2 primary, 3 fallback and active, with `fallbackReturnPct`.
fn fleet_returning_at(strategy: &str, pct: Option<f64>) -> EngineHarness {
    let h = EngineHarness::with(|s| {
        s.strategy = strategy.into();
        s.fallback_return_pct = pct;
    });
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.seed(3, "c@example.com");
    h.mark_fallback(3);
    h.make_live("c@example.com", 3);
    h
}

#[test]
fn fallback_return_pct_unset_keeps_the_hysteresis_margin() {
    for strategy in STRATEGIES {
        // 85% under a 90 line, margin 10: no return.
        let h = fleet_returning_at(strategy, None);
        h.tick_with_usage(&[
            ("1", U::pct(85.0)),
            ("2", U::pct(95.0)),
            ("3", U::pct(20.0)),
        ]);
        assert_eq!(h.reasons(), vec!["staying-on-fallback"], "{strategy}");
        // 79%: 11 points of room, past the margin.
        let h = fleet_returning_at(strategy, None);
        assert_eq!(
            h.tick_with_usage(&[
                ("1", U::pct(79.0)),
                ("2", U::pct(95.0)),
                ("3", U::pct(20.0)),
            ]),
            TickOutcome::Switched,
            "{strategy}"
        );
        assert_eq!(last_switch(&h), Some(("fallback-return".into(), 1)));
    }
}

#[test]
fn fallback_return_pct_zero_takes_any_primary_below_its_lines() {
    for strategy in STRATEGIES {
        let h = fleet_returning_at(strategy, Some(0.0));
        assert_eq!(
            h.tick_with_usage(&[
                ("1", U::pct(89.0)),
                ("2", U::pct(95.0)),
                ("3", U::pct(20.0)),
            ]),
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(
            last_switch(&h),
            Some(("fallback-return".into(), 1)),
            "{strategy}"
        );
        // At its line is not below it.
        let h = fleet_returning_at(strategy, Some(0.0));
        h.tick_with_usage(&[
            ("1", U::pct(90.0)),
            ("2", U::pct(95.0)),
            ("3", U::pct(20.0)),
        ]);
        assert_eq!(h.reasons(), vec!["staying-on-fallback"], "{strategy}");
    }
}

#[test]
fn fallback_return_pct_wider_than_the_margin_waits_longer() {
    for strategy in STRATEGIES {
        let h = fleet_returning_at(strategy, Some(30.0));
        // 25 points of room: enough for the hysteresis margin, not for 30.
        h.tick_with_usage(&[
            ("1", U::pct(65.0)),
            ("2", U::pct(95.0)),
            ("3", U::pct(20.0)),
        ]);
        assert_eq!(h.reasons(), vec!["staying-on-fallback"], "{strategy}");
    }
}

#[test]
fn fallback_return_margin_defaults_to_the_hysteresis_margin() {
    let s = crate::settings::AutoSwitchSettings {
        fallback_return_pct: Some(0.0),
        ..Default::default()
    };
    assert_eq!(s.fallback_return_margin(), 0.0);
    assert_eq!(s.hysteresis_pct, 10.0);
    let d = crate::settings::AutoSwitchSettings::default();
    assert_eq!(d.fallback_return_margin(), d.hysteresis_pct);
}

#[test]
fn team_recovers_and_returns_only_after_the_cooldown() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 1);
        assert_eq!(
            h.tick_with_usage(&[
                ("1", U::pct(95.0)),
                ("2", U::pct(96.0)),
                ("3", U::pct(10.0))
            ]),
            TickOutcome::Switched,
            "{strategy}"
        );
        assert_eq!(h.active_number(), Some(3));
        h.clear_events();

        h.advance(60.0);
        let recovered = [
            ("1", U::pct(20.0)),
            ("2", U::pct(30.0)),
            ("3", U::pct(15.0)),
        ];
        assert_eq!(
            h.tick_with_usage(&recovered),
            TickOutcome::NoAction,
            "{strategy}"
        );
        assert_eq!(h.reasons(), vec!["cooldown"], "{strategy}");
        assert_eq!(h.active_number(), Some(3));

        h.advance(h.settings.cooldown_seconds);
        h.clear_events();
        assert_eq!(
            h.tick_with_usage(&recovered),
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        // Most room first; equal tiers and unknown resets keep that order.
        assert_eq!(
            last_switch(&h),
            Some(("fallback-return".into(), 1)),
            "{strategy}"
        );
        assert_eq!(h.active_number(), Some(1));
        let state = h.state();
        assert_eq!(state["leftTrigger"], "fallback-return");
        assert_eq!(state["lastSwitchTo"], "1");
        // The switch event carries the trigger in its JSON shape.
        let event = h
            .events()
            .into_iter()
            .find(|e| e.kind_name() == "switch")
            .unwrap();
        assert_eq!(event.to_json()["trigger"], "fallback-return");
    }
}

#[test]
fn fallback_return_lands_by_the_strategys_order() {
    // Account 2 resets its weekly window sooner and has the higher tier;
    // account 1 has more room.
    let now = crate::autoswitch::testkit::T0;
    let soon = crate::autoswitch::testkit::iso_at(now + 86_400.0);
    let late = crate::autoswitch::testkit::iso_at(now + 5.0 * 86_400.0);
    let one = json!({"five_hour": {"pct": 10.0}, "seven_day": {"pct": 10.0, "resets_at": late}});
    let two = json!({"five_hour": {"pct": 30.0}, "seven_day": {"pct": 30.0, "resets_at": soon}});
    for (strategy, expected) in [
        ("best", 1),
        ("weekly-first", 2),
        ("consume-first", 2),
        ("priority-consume-first", 2),
    ] {
        let h = fleet(strategy, 3);
        h.set_record(2, "priority", json!(5));
        let outcome = h.tick_with_usage(&[
            ("1", U::val(one.clone())),
            ("2", U::val(two.clone())),
            ("3", U::pct(20.0)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(
            last_switch(&h),
            Some(("fallback-return".into(), expected)),
            "{strategy}"
        );
    }
}

#[test]
fn quarantined_team_lands_on_the_fallback() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 1);
        h.engine
            .quarantine("2", "b@example.com", "invalid_grant")
            .unwrap();
        h.clear_events();
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(95.0)),
            ("2", U::pct(10.0)),
            ("3", U::pct(10.0)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(last_switch(&h), Some(("proactive".into(), 3)), "{strategy}");
    }
}

#[test]
fn a_team_that_fails_freshening_falls_back() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 1);
        h.engine.hooks.set_freshen(Some(Arc::new(|num, _| {
            if num == "2" { "invalid_grant" } else { "ok" }
        })));
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(95.0)),
            ("2", U::pct(10.0)),
            ("3", U::pct(10.0)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert!(h.kinds().contains(&"account-quarantined"), "{strategy}");
        assert_eq!(last_switch(&h), Some(("proactive".into(), 3)), "{strategy}");
    }
}

#[test]
fn a_transient_freshen_failure_does_not_fall_back() {
    let h = fleet("best", 1);
    h.engine.hooks.set_freshen(Some(Arc::new(
        |num, _| if num == "2" { "transient" } else { "ok" },
    )));
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(10.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Error);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn the_fallback_comes_before_an_api_key_account() {
    for strategy in STRATEGIES {
        let mut h = fleet(strategy, 1);
        h.reconfigure(|s| s.include_api_key_accounts = true);
        h.seed(4, "d@example.com");
        h.set_record(4, "kind", json!("api_key"));
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(95.0)),
            ("2", U::pct(96.0)),
            ("3", U::pct(10.0)),
            ("4", U::sentinel(crate::json_output::USAGE_API_KEY)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(h.active_number(), Some(3), "{strategy}");
    }
}

#[test]
fn below_line_nudges_never_pick_the_fallback() {
    let now = crate::autoswitch::testkit::T0;
    let soon = crate::autoswitch::testkit::iso_at(now + 86_400.0);
    let mid = crate::autoswitch::testkit::iso_at(now + 3.0 * 86_400.0);
    let late = crate::autoswitch::testkit::iso_at(now + 5.0 * 86_400.0);
    let at = |pct: f64, reset: &str| {
        U::val(json!({"five_hour": {"pct": pct}, "seven_day": {"pct": pct, "resets_at": reset}}))
    };
    for strategy in STRATEGIES {
        let h = fleet(strategy, 1);
        // The fallback resets soonest, sits in a higher tier and is empty: a
        // nudge would take it if it were a candidate.
        h.set_record(3, "priority", json!(9));
        let outcome = h.tick_with_usage(&[
            ("1", at(50.0, &mid)),
            ("2", at(50.0, &late)),
            ("3", at(0.0, &soon)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::NoAction,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(h.active_number(), Some(1), "{strategy}");
        let expected = match *strategy {
            "consume-first" => "already-consuming-soonest",
            "priority-consume-first" => "already-consuming-priority",
            _ => "below-threshold",
        };
        assert_eq!(h.reasons(), vec![expected], "{strategy}");
    }
}

#[test]
fn a_nudge_with_no_primary_peer_is_below_threshold() {
    for strategy in ["consume-first", "priority-consume-first"] {
        let h = EngineHarness::with(|s| s.strategy = strategy.into());
        h.seed(1, "a@example.com");
        h.seed(3, "c@example.com");
        h.mark_fallback(3);
        h.make_live("a@example.com", 1);
        let outcome = h.tick_with_usage(&[("1", U::pct(50.0)), ("3", U::pct(0.0))]);
        assert_eq!(outcome, TickOutcome::NoAction, "{strategy}");
        assert_eq!(h.reasons(), vec!["below-threshold"], "{strategy}");
    }
}

#[test]
fn an_active_fallback_over_its_line_escapes_to_the_best_option() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 3);
        // Account 2 is the best option under every strategy: most room, and
        // the higher tier for priority-consume-first.
        h.set_record(2, "priority", json!(1));
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(40.0)),
            ("2", U::pct(20.0)),
            ("3", U::pct(95.0)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(last_switch(&h), Some(("proactive".into(), 2)), "{strategy}");
    }
}

#[test]
fn an_active_fallback_over_its_line_with_the_team_spent_moves_to_another_fallback() {
    for strategy in STRATEGIES {
        let h = fleet(strategy, 3);
        h.seed(4, "d@example.com");
        h.mark_fallback(4);
        let outcome = h.tick_with_usage(&[
            ("1", U::pct(100.0)),
            ("2", U::pct(100.0)),
            ("3", U::pct(100.0)),
            ("4", U::pct(10.0)),
        ]);
        assert_eq!(
            outcome,
            TickOutcome::Switched,
            "{strategy}: {:?}",
            h.events()
        );
        assert_eq!(last_switch(&h), Some(("at-limit".into(), 4)), "{strategy}");
    }
}

#[test]
fn only_fallbacks_left_is_not_no_candidates() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed(3, "c@example.com");
    h.mark_fallback(3);
    h.make_live("a@example.com", 1);
    let outcome = h.tick_with_usage(&[("1", U::pct(100.0)), ("3", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.events());
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn a_blind_active_lands_on_a_measured_fallback() {
    use crate::usage_store::UsageEntry;
    let h = EngineHarness::with(|s| s.unhealthy_ticks = 1);
    h.seed(1, "a@example.com");
    h.seed(3, "c@example.com");
    h.mark_fallback(3);
    h.make_live("a@example.com", 1);
    let now = h.now();
    let mut entries = BTreeMap::new();
    // The active's refresh is refused with a 429 and its reading is old.
    entries.insert(
        "1".to_owned(),
        UsageEntry {
            last_good: Some(usage(50.0, None)),
            fetched_at: Some(now - 900.0),
            age_s: Some(900.0),
            last_error: Some("http-429".into()),
            consecutive_failures: 1,
            trust_extended: true,
            ..Default::default()
        },
    );
    entries.insert(
        "3".to_owned(),
        crate::autoswitch::testkit::entry_for(&U::pct(10.0), now),
    );
    let outcome = h.tick_with_entries(entries);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.events());
    assert_eq!(last_switch(&h), Some(("active-stale".into(), 3)));
}

#[test]
fn a_blind_active_fallback_returns_on_a_measured_primary() {
    use crate::usage_store::UsageEntry;
    let h = EngineHarness::with(|s| s.unhealthy_ticks = 1);
    h.seed(1, "a@example.com");
    h.seed(3, "c@example.com");
    h.mark_fallback(3);
    h.make_live("c@example.com", 3);
    let now = h.now();
    let mut entries = BTreeMap::new();
    entries.insert(
        "3".to_owned(),
        UsageEntry {
            last_good: Some(usage(50.0, None)),
            fetched_at: Some(now - 900.0),
            age_s: Some(900.0),
            last_error: Some("http-429".into()),
            consecutive_failures: 1,
            trust_extended: true,
            ..Default::default()
        },
    );
    entries.insert(
        "1".to_owned(),
        crate::autoswitch::testkit::entry_for(&U::pct(10.0), now),
    );
    assert_eq!(
        h.tick_with_entries(entries),
        TickOutcome::Switched,
        "{:?}",
        h.events()
    );
    assert_eq!(last_switch(&h), Some(("active-stale".into(), 1)));
}

/// The real collector, answered from `usage` and counted per account.
fn counting(
    h: &EngineHarness,
    usage: BTreeMap<&'static str, serde_json::Value>,
) -> Arc<Mutex<BTreeMap<String, i64>>> {
    let counts = Arc::new(Mutex::new(BTreeMap::new()));
    let c = counts.clone();
    h.on_usage(move |_, call| {
        *c.lock()
            .unwrap()
            .entry(call.account_num.to_owned())
            .or_insert(0) += 1;
        UsageOutcome {
            usage: usage.get(call.account_num).cloned(),
            ..Default::default()
        }
    });
    counts
}

#[test]
fn an_idle_fallback_is_not_escalated() {
    let h = fleet("best", 1);
    // The active sits in the escalation band: every primary is refreshed.
    let counts = counting(
        &h,
        BTreeMap::from([
            ("1", usage(80.0, None)),
            ("2", usage(10.0, None)),
            ("3", usage(10.0, None)),
        ]),
    );
    assert_eq!(h.engine.tick(), TickOutcome::NoAction, "{:?}", h.events());
    let seen = counts.lock().unwrap().clone();
    assert_eq!(seen.get("1"), Some(&1));
    assert_eq!(seen.get("2"), Some(&1));
    assert_eq!(seen.get("3"), None, "the fallback was escalated: {seen:?}");
}

#[test]
fn an_idle_fallback_takes_the_slow_slot_when_no_primary_is_due() {
    let h = fleet("best", 1);
    let counts = counting(
        &h,
        BTreeMap::from([
            ("1", usage(10.0, None)),
            ("2", usage(10.0, None)),
            ("3", usage(10.0, None)),
        ]),
    );
    h.engine.tick();
    assert_eq!(counts.lock().unwrap().get("3"), None);
    h.advance(60.0);
    h.engine.tick();
    // Account 2 is not due yet, so the alternate slot reads the fallback.
    assert_eq!(counts.lock().unwrap().get("3"), Some(&1));
}

#[test]
fn the_tick_that_admits_a_fallback_fetches_it() {
    let h = fleet("best", 1);
    let counts = counting(
        &h,
        BTreeMap::from([
            ("1", usage(95.0, None)),
            ("2", usage(96.0, None)),
            ("3", usage(10.0, None)),
        ]),
    );
    assert_eq!(h.engine.tick(), TickOutcome::Switched, "{:?}", h.events());
    assert_eq!(counts.lock().unwrap().get("3"), Some(&1));
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn a_fallback_threshold_counts_toward_cadence_only_while_active() {
    let h = fleet("best", 1);
    h.set_record(3, "threshold", json!(50.0));
    h.tick_with_usage(&[
        ("1", U::pct(10.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(10.0)),
    ]);
    assert_eq!(h.sw.poll_policy_inputs().threshold, 90.0);
    h.make_live("c@example.com", 3);
    h.tick_with_usage(&[
        ("1", U::pct(10.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(10.0)),
    ]);
    assert_eq!(h.sw.poll_policy_inputs().threshold, 50.0);
}

#[test]
fn an_active_fallback_never_wins_a_priority_tie() {
    let h = fleet("priority-consume-first", 3);
    // Over its line: the escape ranks the primaries without the active's key.
    h.set_record(3, "priority", json!(9));
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(40.0)),
        ("2", U::pct(20.0)),
        ("3", U::pct(95.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.events());
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn the_staying_reason_is_in_the_json_stream() {
    let h = fleet("best", 3);
    h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(96.0)),
        ("3", U::pct(20.0)),
    ]);
    let event = h
        .events()
        .into_iter()
        .find(|e| matches!(e.kind, EventKind::NoSwitch { .. }))
        .unwrap();
    let payload = event.to_json();
    assert_eq!(payload["event"], "no-switch");
    assert_eq!(payload["reason"], "staying-on-fallback");
    assert_eq!(payload["schemaVersion"], 1);
}

#[test]
fn the_switch_history_records_the_entry_and_the_return() {
    let h = fleet("best", 1);
    h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(100.0)),
        ("3", U::pct(10.0)),
    ]);
    assert_eq!(h.active_number(), Some(3));
    let records = crate::switch_history::read(&h.sw.backup_dir);
    assert_eq!(records.len(), 1);
    let entry = &records[0];
    assert_eq!((entry.from.as_deref(), entry.to.as_str()), (Some("1"), "3"));
    assert_eq!(entry.trigger, "proactive");
    assert!(entry.to_fallback && !entry.from_fallback);
    assert_eq!(
        entry.detail.as_deref(),
        Some("#1 5h 95% (line 90%), #2 5h 100% (line 90%)")
    );

    // An hour on the fallback, then the team recovers.
    h.advance(3600.0);
    let report = h.sw.current_fallback_report().unwrap().unwrap();
    assert!(report.active);
    assert_eq!(report.current_stint_seconds(h.sw.now()), Some(3600.0));
    h.tick_with_usage(&[
        ("1", U::pct(20.0)),
        ("2", U::pct(30.0)),
        ("3", U::pct(15.0)),
    ]);
    assert_eq!(h.active_number(), Some(1));
    let records = crate::switch_history::read(&h.sw.backup_dir);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].trigger, "fallback-return");
    assert!(records[1].from_fallback && !records[1].to_fallback);
    assert_eq!(records[1].detail, None);
    let report = h.sw.current_fallback_report().unwrap().unwrap();
    assert!(!report.active);
    assert_eq!(report.last7d_seconds, 3600.0);
    assert_eq!(report.entries7d, 1);
}
