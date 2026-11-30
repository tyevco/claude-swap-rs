//! Strategies and the all-above escape (tests/test_autoswitch.py:
//! `TestModelAwareSwitch`, `TestConsumeFirstStrategy`,
//! `TestWeeklyFirstStrategy`, `TestConsumeFirstDepartureRecordsItsOwnTrigger`,
//! `TestEveryAccountAboveThreshold`, `TestAllAboveRoomIsDistanceToTheLimit`,
//! `TestASoonerResetNeverBuysAMove`, `TestAHeadroomTieTakesTheSoonerReset`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::autoswitch::testkit::{EngineHarness, U, entry_for, iso_at, usage};
use crate::autoswitch::{
    EventKind, Headroom, NO_RESET_FALLBACK_S, Reading, State, TickOutcome, Usage,
};
use crate::json_output::USAGE_TOKEN_EXPIRED;
use crate::poll_policy::{self, PlanInput};
use crate::settings::{AutoSwitchSettings, load_settings, set_setting};
use crate::usage_store::UsageEntry;

// -- helpers -----------------------------------------------------------------

/// `_model_usage`: a low 5h/7d with a per-model (Fable) weekly window.
fn model_usage(five_h: f64, fable: f64) -> U {
    U::val(json!({
        "five_hour": {"pct": five_h},
        "seven_day": {"pct": 0.0},
        "scoped": [{"name": "Fable", "pct": fable}],
    }))
}

// Weekly resets in ascending order; the 2024 dates are far in the future of
// the harness clock (≈ 1970-01-12), R_PAST before it.
const R_PAST: &str = "1970-01-10T00:00:00Z";
const R_SOON: &str = "2024-01-05T00:00:00Z";
const R_LATER: &str = "2024-01-08T00:00:00Z";
const R_LATEST: &str = "2024-01-10T00:00:00Z";

/// `_usage7`: an explicit 7-day window.
fn u7v(pct5: f64, pct7: f64, reset7: Option<&str>) -> Value {
    let mut seven = json!({"pct": pct7});
    if let Some(r) = reset7 {
        seven["resets_at"] = json!(r);
    }
    json!({"five_hour": {"pct": pct5}, "seven_day": seven})
}

fn u7(pct5: f64, pct7: f64, reset7: &str) -> U {
    U::val(u7v(pct5, pct7, Some(reset7)))
}

fn u7n(pct5: f64, pct7: f64) -> U {
    U::val(u7v(pct5, pct7, None))
}

/// `_usage57`: both windows with optional resets.
fn u57(pct5: f64, reset5: Option<&str>, pct7: f64, reset7: Option<&str>) -> U {
    let mut five = json!({"pct": pct5});
    if let Some(r) = reset5 {
        five["resets_at"] = json!(r);
    }
    let mut seven = json!({"pct": pct7});
    if let Some(r) = reset7 {
        seven["resets_at"] = json!(r);
    }
    U::val(json!({"five_hour": five, "seven_day": seven}))
}

fn pct(p: f64) -> U {
    U::pct(p)
}

fn pct_at(p: f64, at: &str) -> U {
    U::pct_at(p, at)
}

/// `_at(harness, seconds)`.
fn at(h: &EngineHarness, seconds: f64) -> String {
    iso_at(h.now() + seconds)
}

/// `n` accounts `<n>@example.com`, account 1 live.
fn fleet(n: i64, edit: impl FnOnce(&mut AutoSwitchSettings)) -> EngineHarness {
    let h = EngineHarness::with(edit);
    for num in 1..=n {
        h.seed(num, &format!("{num}@example.com"));
    }
    h.make_live("1@example.com", 1);
    h
}

fn models(m: &str) -> impl FnOnce(&mut AutoSwitchSettings) + '_ {
    move |s| s.model = Some(m.into())
}

fn consume_first() -> EngineHarness {
    EngineHarness::standard_with(|s| s.strategy = "consume-first".into())
}

fn first_switch(h: &EngineHarness) -> (String, Option<Value>) {
    h.events()
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::Switch { trigger, to, .. } => Some((trigger, to)),
            _ => None,
        })
        .expect("a switch event")
}

fn has_switch(h: &EngineHarness) -> bool {
    h.events()
        .iter()
        .any(|e| matches!(e.kind, EventKind::Switch { .. }))
}

fn exhausted_at(h: &EngineHarness) -> Option<String> {
    h.events()
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::AllExhausted { earliest_reset_at } => Some(earliest_reset_at),
            _ => None,
        })
        .expect("an all-exhausted event")
}

fn config_warnings(h: &EngineHarness) -> Vec<(String, Value)> {
    h.events()
        .into_iter()
        .filter_map(|e| match &e.kind {
            EventKind::ConfigWarning { message } => Some((message.clone(), e.to_json())),
            _ => None,
        })
        .collect()
}

fn entries_of(view: &[(&str, U)], now: f64) -> BTreeMap<String, UsageEntry> {
    view.iter()
        .map(|(n, v)| ((*n).to_owned(), entry_for(v, now)))
        .collect()
}

// -- TestModelAwareSwitch ------------------------------------------------------

#[test]
fn model_maxed_switches_despite_session_headroom() {
    // Active #1: 5h only 5% used, but Fable is maxed: it must leave.
    let h = EngineHarness::standard_with(models("Fable"));
    let outcome = h.tick_with_usage(&[
        ("1", model_usage(5.0, 100.0)),
        ("2", model_usage(5.0, 30.0)),
        ("3", model_usage(5.0, 60.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2)); // most Fable headroom
    assert_eq!(
        first_switch(&h).1,
        Some(json!({"number": 2, "email": "b@example.com"}))
    );
}

#[test]
fn without_model_setting_the_same_usage_holds() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", model_usage(5.0, 100.0)),
        ("2", model_usage(5.0, 30.0)),
        ("3", model_usage(5.0, 60.0)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

#[test]
fn model_headroom_still_gated_by_session_window() {
    let h = EngineHarness::standard_with(models("Fable"));
    let outcome = h.tick_with_usage(&[
        ("1", model_usage(100.0, 40.0)),
        ("2", model_usage(10.0, 40.0)),
        ("3", model_usage(20.0, 40.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn comma_separated_models_switch_on_any() {
    let h = EngineHarness::standard_with(models("Fable,Opus"));
    let u = |five: f64, fable: f64, opus: f64| {
        U::val(json!({
            "five_hour": {"pct": five},
            "seven_day": {"pct": 0.0},
            "scoped": [{"name": "Fable", "pct": fable}, {"name": "Opus", "pct": opus}],
        }))
    };
    let outcome = h.tick_with_usage(&[
        ("1", u(5.0, 20.0, 100.0)), // Opus maxed
        ("2", u(5.0, 20.0, 30.0)),  // most headroom
        ("3", u(5.0, 20.0, 70.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn all_sentinel_binds_every_scoped_window() {
    let h = EngineHarness::standard_with(models("all"));
    let u = |name: &str, p: f64| {
        U::val(json!({
            "five_hour": {"pct": 5.0}, "seven_day": {"pct": 0.0},
            "scoped": [{"name": name, "pct": p}],
        }))
    };
    let outcome = h.tick_with_usage(&[
        ("1", u("Sonnet", 100.0)),
        ("2", u("Sonnet", 20.0)),
        ("3", u("Opus", 60.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn dual_exhausted_candidate_recovers_at_its_later_reset() {
    // #2 is blocked on its 5h (12:00) and Fable (15:00): usable only at the
    // later one; #3 recovers at 20:00. The wake is #2's Fable reset.
    let h = EngineHarness::standard_with(models("Fable"));
    let fable_reset = "2026-07-05T15:00:00Z";
    let outcome = h.tick_with_usage(&[
        ("1", model_usage(95.0, 10.0)),
        (
            "2",
            U::val(json!({
                "five_hour": {"pct": 100.0, "resets_at": "2026-07-05T12:00:00Z"},
                "seven_day": {"pct": 0.0},
                "scoped": [{"name": "Fable", "pct": 100.0, "resets_at": fable_reset}],
            })),
        ),
        (
            "3",
            U::val(json!({
                "five_hour": {"pct": 100.0, "resets_at": "2026-07-05T20:00:00Z"},
                "seven_day": {"pct": 0.0},
            })),
        ),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(exhausted_at(&h).as_deref(), Some(fable_reset));
}

#[test]
fn unknown_recovery_falls_back_instead_of_oversleeping() {
    // #2 is exhausted with NO reset: it could recover any moment, so the wake
    // time is unprovable and the bounded blocked cadence applies.
    let h = EngineHarness::standard_with(models("Fable"));
    let outcome = h.tick_with_usage(&[
        ("1", model_usage(95.0, 10.0)),
        (
            "2",
            U::val(json!({
                "five_hour": {"pct": 0.0},
                "seven_day": {"pct": 0.0},
                "scoped": [{"name": "Fable", "pct": 100.0}],
            })),
        ),
        (
            "3",
            U::val(json!({
                "five_hour": {"pct": 100.0, "resets_at": "2026-07-05T20:00:00Z"},
                "seven_day": {"pct": 0.0},
            })),
        ),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(exhausted_at(&h), None);
    assert_eq!(h.engine.runtime().sleep_until_ts, None);
    assert_eq!(h.engine.next_delay(outcome), NO_RESET_FALLBACK_S);
}

#[test]
fn scoped_only_exhaustion_drives_the_wake_time() {
    let h = EngineHarness::standard_with(models("Fable"));
    let fable_reset = "2026-07-06T09:00:00Z";
    let blocked = || {
        U::val(json!({
            "five_hour": {"pct": 3.0, "resets_at": "2026-07-05T12:00:00Z"},
            "seven_day": {"pct": 0.0},
            "scoped": [{"name": "Fable", "pct": 100.0, "resets_at": fable_reset}],
        }))
    };
    let outcome = h.tick_with_usage(&[
        ("1", model_usage(95.0, 10.0)),
        ("2", blocked()),
        ("3", blocked()),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(exhausted_at(&h).as_deref(), Some(fable_reset));
}

#[test]
fn scoped_binding_window_keeps_active_cadence_tight() {
    // Fable moving at 88% is inside the escalation band: urgent with the
    // model configured, plain decay without it.
    let U::Val(prev) = model_usage(5.0, 84.0) else {
        unreachable!()
    };
    let U::Val(new) = model_usage(5.0, 88.0) else {
        unreachable!()
    };
    let plan = |m: &[&str]| {
        poll_policy::plan_after_fetch(
            &PlanInput {
                prev_interval_s: Some(poll_policy::MIN_INTERVAL_S),
                prev_usage: Some(&prev),
                new_usage: Some(&new),
                is_active: true,
                threshold: 90.0,
                models: m,
                recent_429: false,
                now: 1000.0,
                weekly_threshold: None,
            },
            &mut || 0.5,
        )
        .1
    };
    assert_eq!(plan(&["Fable"]), poll_policy::URGENT_INTERVAL_S);
    assert!(plan(&[]) > poll_policy::MIN_INTERVAL_S);
}

#[test]
fn unmatched_model_name_warns_once() {
    let h = EngineHarness::standard_with(models("Fabel")); // deliberate typo
    let view = || {
        [
            ("1", model_usage(5.0, 10.0)),
            ("2", model_usage(5.0, 10.0)),
            ("3", model_usage(5.0, 10.0)),
        ]
    };
    h.tick_with_usage(&view());
    let warnings = config_warnings(&h);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].0.contains("Fabel"));
    assert_eq!(warnings[0].1["event"], "config-warning");
    h.tick_with_usage(&view());
    assert_eq!(config_warnings(&h).len(), 1); // once per run, not per tick
}

#[test]
fn no_false_warning_while_an_account_is_unreadable() {
    let h = EngineHarness::standard_with(models("Fabel"));
    h.tick_with_usage(&[
        ("1", model_usage(5.0, 10.0)),
        ("2", model_usage(5.0, 10.0)),
        ("3", U::None),
    ]);
    assert!(config_warnings(&h).is_empty());
    h.tick_with_usage(&[
        ("1", model_usage(5.0, 10.0)),
        ("2", model_usage(5.0, 10.0)),
        ("3", model_usage(5.0, 10.0)),
    ]);
    assert!(!config_warnings(&h).is_empty());
}

#[test]
fn matching_name_never_warns() {
    let h = EngineHarness::standard_with(models("Fable"));
    h.tick_with_usage(&[
        ("1", model_usage(5.0, 10.0)),
        ("2", model_usage(5.0, 10.0)),
        ("3", model_usage(5.0, 10.0)),
    ]);
    assert!(config_warnings(&h).is_empty());
}

// -- TestConsumeFirstStrategy ---------------------------------------------------

#[test]
fn below_threshold_switches_to_soonest_weekly_reset() {
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_LATER)),
        ("2", u7(10.0, 10.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    let (trigger, to) = first_switch(&h);
    assert_eq!(trigger, "consume-first");
    assert_eq!(to, Some(json!({"number": 2, "email": "b@example.com"})));
}

#[test]
fn stays_when_active_already_resets_soonest() {
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_SOON)),
        ("2", u7(10.0, 10.0, R_LATER)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["already-consuming-soonest"]);
}

#[test]
fn over_threshold_prefers_soonest_reset_over_max_headroom() {
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATER)),
        ("2", u7(50.0, 40.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn a_consume_first_target_must_still_be_healthy() {
    // A 96% account whose weekly window resets sooner is not a landing:
    // it re-triggers next tick. Two accounts on purpose, so a third healthy
    // peer cannot hide the defect.
    let h = EngineHarness::with(|s| s.strategy = "consume-first".into());
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    let outcome = h.tick_with_usage(&[
        ("1", u7(40.0, 40.0, R_LATEST)),
        ("2", u7(96.0, 96.0, R_SOON)),
    ]);
    assert_ne!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn respects_cooldown() {
    let h = consume_first();
    h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_LATER)),
        ("2", u7(10.0, 10.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(h.active_number(), Some(2));
    h.clear_events();
    let outcome = h.tick_with_usage(&[
        ("2", u7(20.0, 20.0, R_LATER)),
        ("1", u7(10.0, 10.0, R_LATEST)),
        ("3", u7(10.0, 10.0, R_SOON)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(2));
    assert!(h.reasons().contains(&"cooldown".to_owned()));
}

#[test]
fn locked_recheck_stops_concurrent_engine() {
    // The tick-level cooldown gate reads state before the lock; only the
    // recheck inside `perform` serializes two engines. The loser reads its
    // state, then (during its collection) the winner switches 1 -> 2; the
    // loser's view ranks #3 and reaches `perform`, where the locked recheck
    // must stop it.
    let h = consume_first();
    let winner = Arc::new(h.make_engine(false));
    let now = h.now();
    let winner_view = entries_of(
        &[
            ("1", u7(20.0, 20.0, R_LATER)),
            ("2", u7(10.0, 10.0, R_SOON)),
            ("3", u7(10.0, 10.0, R_LATEST)),
        ],
        now,
    );
    winner
        .hooks
        .set_entries(Some(Arc::new(move |_, _, _| Ok(winner_view.clone()))));
    let loser_view = entries_of(
        &[
            ("1", u7(20.0, 20.0, R_LATER)),
            ("2", u7(10.0, 10.0, R_LATEST)),
            ("3", u7(10.0, 10.0, R_SOON)),
        ],
        now,
    );
    let raced = Arc::new(AtomicBool::new(false));
    let (w, r) = (winner.clone(), raced.clone());
    h.engine.hooks.set_entries(Some(Arc::new(move |_, _, _| {
        if !r.swap(true, Ordering::SeqCst) {
            assert_eq!(w.tick(), TickOutcome::Switched);
        }
        Ok(loser_view.clone())
    })));
    let outcome = h.engine.tick();
    assert_eq!(h.active_number(), Some(2)); // no double switch
    assert_eq!(outcome, TickOutcome::NoAction, "{:?}", h.events());
    assert!(h.reasons().contains(&"cooldown".to_owned()));
}

#[test]
fn reset_unknown_when_active_reset_missing() {
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7n(20.0, 20.0)),
        ("2", u7(10.0, 10.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["reset-unknown"]);
}

#[test]
fn unreadable_candidates_stay_no_comparison() {
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_LATER)),
        ("2", U::None),
        ("3", U::None),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.reasons(), vec!["no-comparison"]);
}

#[test]
fn exhausted_candidates_hold_without_false_reset_claim() {
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_LATER)),
        ("2", u7(100.0, 100.0, R_SOON)),
        ("3", u7(100.0, 100.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    let holds: Vec<(String, String)> = h
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::NoSwitch { reason, detail } => Some((reason, detail)),
            _ => None,
        })
        .collect();
    assert_eq!(
        holds,
        vec![(
            "already-consuming-soonest".to_owned(),
            "no sooner-resetting account with room to spare".to_owned()
        )]
    );
}

#[test]
fn single_account_below_threshold_is_no_action() {
    // Exit-code parity with `best`: no candidates and healthy is NO_ACTION.
    let h = EngineHarness::with(|s| s.strategy = "consume-first".into());
    h.seed(1, "a@example.com");
    h.make_live("a@example.com", 1);
    let outcome = h.tick_with_usage(&[("1", u7(20.0, 20.0, R_SOON))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

#[test]
fn api_key_only_peers_below_threshold_is_no_action() {
    // Included API-key accounts are never consume-first targets.
    let h = EngineHarness::with(|s| {
        s.strategy = "consume-first".into();
        s.include_api_key_accounts = true;
    });
    h.seed(1, "a@example.com");
    h.seed(2, "key@token.local");
    h.make_live("a@example.com", 1);
    h.set_record(2, "kind", json!("api_key"));
    let outcome =
        h.tick_with_usage(&[("1", u7(20.0, 20.0, R_SOON)), ("2", U::sentinel("api key"))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

#[test]
fn skips_sooner_account_that_is_exhausted() {
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_LATEST)),
        ("2", u7(100.0, 100.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATER)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn best_strategy_unaffected_below_threshold() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    let outcome = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_LATER)),
        ("2", u7(10.0, 10.0, R_SOON)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

#[test]
fn candidate_with_past_reset_is_not_selected() {
    // An elapsed `resets_at` ranks as unknown, never as "soonest".
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_LATER)),
        ("2", u7(10.0, 10.0, R_PAST)),
        ("3", u7(10.0, 10.0, R_SOON)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
    assert_eq!(
        first_switch(&h).1,
        Some(json!({"number": 3, "email": "c@example.com"}))
    );
}

#[test]
fn active_past_reset_holds_reset_unknown() {
    let h = consume_first();
    let outcome = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_PAST)),
        ("2", u7(10.0, 10.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATER)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["reset-unknown"]);
}

/// `_two_phase_tick`: stored-snapshot collections serve `stored`, the
/// all-candidates escalation serves `fresh`. These ticks sit outside the
/// escalation band, so the only all-candidates call is the phase-2 refetch.
fn two_phase_tick(
    h: &EngineHarness,
    stored: &[(&str, U)],
    fresh: &[(&str, U)],
) -> (TickOutcome, Vec<BTreeSet<String>>) {
    let now = h.now();
    let stored = entries_of(stored, now);
    let fresh = entries_of(fresh, now);
    let all: BTreeSet<String> = ["1", "2", "3"].iter().map(|s| (*s).to_owned()).collect();
    let sets = Arc::new(Mutex::new(Vec::new()));
    let seen = sets.clone();
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |_, fetch, _| {
            let requested = fetch.cloned().unwrap_or_default();
            let view = if requested == all { &fresh } else { &stored };
            seen.lock().unwrap().push(requested);
            Ok(view.clone())
        })));
    let outcome = h.engine.tick();
    h.engine.hooks.set_entries(None);
    let sets = sets.lock().unwrap().clone();
    (outcome, sets)
}

fn all3() -> BTreeSet<String> {
    ["1", "2", "3"].iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn two_phase_refetch_disqualifies_stale_pick() {
    let h = consume_first();
    let (outcome, sets) = two_phase_tick(
        &h,
        &[
            ("1", u7(20.0, 20.0, R_LATER)),
            ("2", u7(10.0, 10.0, R_SOON)),
            ("3", u7(10.0, 10.0, R_LATEST)),
        ],
        &[
            ("1", u7(20.0, 20.0, R_LATER)),
            ("2", u7(100.0, 100.0, R_SOON)), // burned out since the snapshot
            ("3", u7(10.0, 10.0, R_LATEST)),
        ],
    );
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["already-consuming-soonest"]);
    assert_eq!(sets.iter().filter(|s| **s == all3()).count(), 1);
}

#[test]
fn two_phase_refetch_confirms_switch() {
    let h = consume_first();
    let view = || {
        [
            ("1", u7(20.0, 20.0, R_LATER)),
            ("2", u7(10.0, 10.0, R_SOON)),
            ("3", u7(10.0, 10.0, R_LATEST)),
        ]
    };
    let (outcome, sets) = two_phase_tick(&h, &view(), &view());
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert!(sets.contains(&all3()));
}

#[test]
fn two_phase_refetch_reranks_to_fresh_best() {
    let h = consume_first();
    let (outcome, _) = two_phase_tick(
        &h,
        &[
            ("1", u7(20.0, 20.0, R_LATEST)),
            ("2", u7(10.0, 10.0, R_SOON)),
            ("3", u7(10.0, 10.0, R_LATER)),
        ],
        &[
            ("1", u7(20.0, 20.0, R_LATEST)),
            ("2", u7(10.0, 10.0, R_LATER)),
            ("3", u7(10.0, 10.0, R_SOON)),
        ],
    );
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn threshold_crossed_in_phase_two_holds_then_escapes_next_tick() {
    // Phase 2 never re-classifies the trigger: the tick holds, and the next
    // classifies at-limit and escapes.
    let h = consume_first();
    let fresh = || {
        [
            ("1", u7(100.0, 20.0, R_LATER)),
            ("2", u7(10.0, 10.0, R_LATEST)),
            ("3", u7(10.0, 10.0, R_LATEST)),
        ]
    };
    let (outcome, sets) = two_phase_tick(
        &h,
        &[
            ("1", u7(20.0, 20.0, R_LATER)),
            ("2", u7(10.0, 10.0, R_SOON)),
            ("3", u7(10.0, 10.0, R_LATEST)),
        ],
        &fresh(),
    );
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert!(!has_switch(&h));
    assert!(sets.contains(&all3()));
    assert_eq!(h.reasons(), vec!["already-consuming-soonest"]);
    h.clear_events();
    let outcome = h.tick_with_usage(&fresh());
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(first_switch(&h).0, "at-limit");
}

// -- TestWeeklyFirstStrategy --------------------------------------------------

fn weekly_first(n: i64, edit: impl FnOnce(&mut AutoSwitchSettings)) -> EngineHarness {
    fleet(n, |s| {
        s.strategy = "weekly-first".into();
        edit(s);
    })
}

#[test]
fn weekly_first_is_a_valid_setting() {
    let h = EngineHarness::new();
    let root = h.sw.backup_dir.clone();
    set_setting(&h.base.env, &root, "autoswitch.strategy", "weekly-first").unwrap();
    assert_eq!(load_settings(&root).strategy, "weekly-first");
}

#[test]
fn weekly_first_holds_below_the_line_even_with_a_sooner_reset() {
    let h = weekly_first(3, |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(50.0, 20.0, R_LATEST)),
        ("2", u7(10.0, 10.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATER)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

#[test]
fn weekly_first_at_the_line_takes_the_soonest_reset_over_more_headroom() {
    let h = weekly_first(3, |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATER)),
        ("2", u7(50.0, 40.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(first_switch(&h).0, "proactive");
}

#[test]
fn weekly_first_weekly_line_departure_also_ranks_by_weekly_reset() {
    let h = weekly_first(3, |s| s.weekly_threshold = Some(97.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(10.0, 98.0, R_LATER)),
        ("2", u7(30.0, 60.0, R_SOON)),
        ("3", u7(5.0, 5.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn weekly_first_headroom_breaks_a_reset_tie() {
    let h = weekly_first(3, |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATER)),
        ("2", u7(50.0, 40.0, R_SOON)),
        ("3", u7(20.0, 30.0, R_SOON)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn weekly_first_respects_the_hysteresis_margin() {
    // Active 91% (9 pts) needs a target with 19: #2 (soonest) has 15.
    let h = weekly_first(4, |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(91.0, 20.0, R_LATEST)),
        ("2", u7(85.0, 20.0, R_SOON)),
        ("3", u7(75.0, 20.0, R_LATER)),
        ("4", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn weekly_first_skips_ineligible_sooner_resets() {
    let h = weekly_first(5, |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATEST)),
        ("2", u7(10.0, 95.0, R_SOON)), // weekly over the line
        ("3", U::None),                // unreadable
        ("4", u7(50.0, 40.0, R_LATER)),
        ("5", u7(5.0, 5.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(4));
}

#[test]
fn weekly_first_all_over_the_lines_falls_back_to_the_most_room() {
    let h = weekly_first(3, |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 50.0, R_LATER)),
        ("2", u7(97.0, 50.0, R_SOON)),
        ("3", u7(91.0, 50.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn weekly_first_at_limit_escape_ranks_like_best() {
    let h = weekly_first(3, |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 50.0, R_LATER)),
        ("2", u7(97.0, 50.0, R_SOON)),
        ("3", u7(60.0, 50.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_switch(&h).0, "at-limit");
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn weekly_first_failover_ranks_like_best() {
    let h = weekly_first(3, |_| {});
    let view = || {
        [
            ("1", U::None),
            ("2", u7(50.0, 40.0, R_SOON)),
            ("3", u7(10.0, 10.0, R_LATEST)),
        ]
    };
    assert_eq!(h.tick_with_usage(&view()), TickOutcome::NoAction);
    assert_eq!(h.tick_with_usage(&view()), TickOutcome::NoAction);
    assert_eq!(h.tick_with_usage(&view()), TickOutcome::Switched);
    assert_eq!(first_switch(&h).0, "failover");
    assert_eq!(h.active_number(), Some(3));
}

// -- TestConsumeFirstDepartureRecordsItsOwnTrigger ------------------------------

/// Peer 1 at 11 pts, active 2 at 5 pts, no resets anywhere.
fn null_snapshot_recovered(state: Value) -> bool {
    let h = EngineHarness::new();
    let usage: Usage = [
        ("1".to_owned(), Reading::Usage(usage(89.0, None))),
        ("2".to_owned(), Reading::Usage(usage(95.0, None))),
    ]
    .into_iter()
    .collect();
    let headroom: Headroom = [("1".to_owned(), Some(11.0))].into_iter().collect();
    let state: State = state.as_object().unwrap().clone();
    h.engine.left_account_recovered(
        &state,
        &usage,
        &headroom,
        Some(5.0),
        &AutoSwitchSettings::default(),
        1_000_000.0,
        Some("2"),
        None,
        None,
    )
}

#[test]
fn the_null_snapshot_answers_differently_by_recorded_trigger() {
    // Failover's landing floor releases an 11-point peer; an ordinary
    // (consume-first) departure's dominance leg (> 13) does not.
    let failover = null_snapshot_recovered(json!({
        "lastSwitchFrom": "1", "leftHeadroom": null, "leftRecoveryAt": null,
        "leftTrigger": "failover",
    }));
    let ordinary = null_snapshot_recovered(json!({
        "lastSwitchFrom": "1", "leftHeadroom": null, "leftRecoveryAt": null,
        "leftTrigger": "consume-first",
    }));
    assert!(failover);
    assert!(!ordinary);
}

#[test]
fn pre_upgrade_null_snapshot_without_left_trigger_still_infers_failover() {
    assert!(null_snapshot_recovered(json!({
        "lastSwitchFrom": "1", "leftHeadroom": null, "leftRecoveryAt": null,
    })));
}

#[test]
fn a_legacy_record_with_a_real_left_headroom_is_never_forced_through_the_failover_legs() {
    assert!(!null_snapshot_recovered(json!({
        "lastSwitchFrom": "1", "leftHeadroom": 10.0, "leftRecoveryAt": null,
    })));
}

#[test]
fn end_to_end_consume_first_departure_records_its_own_trigger() {
    let h = EngineHarness::with(|s| s.strategy = "consume-first".into());
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    let out = h.tick_with_usage(&[
        ("1", u7(20.0, 20.0, R_LATER)),
        ("2", u7(10.0, 10.0, R_SOON)),
    ]);
    assert_eq!(out, TickOutcome::Switched);
    assert_eq!(h.engine.read_state()["leftTrigger"], "consume-first");
}

#[test]
fn end_to_end_failover_departure_records_its_own_trigger() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    let mut out = TickOutcome::Error;
    for _ in 0..3 {
        out = h.tick_with_usage(&[("1", U::None), ("2", pct(4.0))]);
        h.advance(60.0);
    }
    assert_eq!(out, TickOutcome::Switched);
    assert_eq!(h.engine.read_state()["leftTrigger"], "failover");
}

// -- TestEveryAccountAboveThreshold ----------------------------------------------

#[test]
fn moves_to_the_account_with_the_most_room() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(99.0, &at(&h, 7200.0))),
        ("2", pct_at(100.0, &at(&h, 600.0))), // at limit: never a target
        ("3", pct_at(95.0, &at(&h, 480.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn most_room_wins_over_a_sooner_reset() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(99.0, &at(&h, 3600.0))),
        ("2", pct_at(91.0, &at(&h, 3.0 * 3600.0))),
        ("3", pct_at(97.0, &at(&h, 300.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn the_measured_late_switch_lands_on_the_most_room() {
    // 2026-10-16, threshold 80: account 3 (19 pts) against the active's 10
    // needs the capped margin as well as the headroom ranking.
    let h = fleet(5, |s| {
        s.threshold = 80.0;
        s.strategy = "consume-first".into();
    });
    let outcome = h.tick_with_usage(&[
        ("1", u57(0.0, None, 90.0, Some(&at(&h, 3.0 * 86400.0)))),
        (
            "2",
            u57(
                99.0,
                Some(&at(&h, 1200.0)),
                33.0,
                Some(&at(&h, 5.0 * 86400.0)),
            ),
        ),
        (
            "3",
            u57(
                81.0,
                Some(&at(&h, 7200.0)),
                11.0,
                Some(&at(&h, 6.0 * 86400.0)),
            ),
        ),
        (
            "4",
            u57(
                36.0,
                Some(&at(&h, 10800.0)),
                84.0,
                Some(&at(&h, 2.0 * 86400.0)),
            ),
        ),
        ("5", u57(0.0, None, 87.0, Some(&at(&h, 86400.0)))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn consume_first_ranks_by_room_not_by_weekly_reset() {
    let h = fleet(3, |s| s.strategy = "consume-first".into());
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 50.0, R_LATER)),
        ("2", u7(97.0, 50.0, R_SOON)),
        ("3", u7(91.0, 50.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn an_at_limit_escape_ranks_by_room_under_consume_first() {
    let h = fleet(3, |s| s.strategy = "consume-first".into());
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 50.0, R_LATER)),
        ("2", u7(97.0, 50.0, R_SOON)),
        ("3", u7(91.0, 50.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_switch(&h).0, "at-limit");
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn a_failover_ranks_by_room_when_every_candidate_is_above() {
    let h = fleet(3, |s| s.strategy = "consume-first".into());
    let mut outcome = TickOutcome::Error;
    for _ in 0..3 {
        outcome = h.tick_with_usage(&[
            ("1", U::None),
            ("2", u7(97.0, 50.0, R_SOON)),
            ("3", u7(91.0, 50.0, R_LATEST)),
        ]);
        h.advance(60.0);
    }
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_switch(&h).0, "failover");
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn a_failover_with_a_healthy_candidate_keeps_its_strategy() {
    let h = fleet(3, |s| s.strategy = "consume-first".into());
    let mut outcome = TickOutcome::Error;
    for _ in 0..3 {
        outcome = h.tick_with_usage(&[
            ("1", U::None),
            ("2", u7(40.0, 40.0, R_SOON)),
            ("3", u7(10.0, 10.0, R_LATEST)),
        ]);
        h.advance(60.0);
    }
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn a_single_healthy_peer_still_wins_normally() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(99.0, &at(&h, 3600.0))),
        ("2", pct_at(95.0, &at(&h, 60.0))),
        ("3", pct_at(20.0, &at(&h, 5.0 * 3600.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn all_above_below_threshold_is_untouched() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[("1", pct(50.0)), ("2", pct(10.0)), ("3", pct(10.0))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn all_at_limit_still_reports_exhausted() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(100.0, &at(&h, 600.0))),
        ("2", pct_at(100.0, &at(&h, 300.0))),
        ("3", pct_at(100.0, &at(&h, 900.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn an_unknown_reset_loses_a_headroom_tie() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(99.0, &at(&h, 3600.0))),
        ("2", pct(95.0)),
        ("3", pct_at(95.0, &at(&h, 600.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn does_not_flap_between_two_near_equal_accounts() {
    let h = EngineHarness::standard();
    let first = h.tick_with_usage(&[("1", pct(96.0)), ("2", pct(95.0)), ("3", pct(100.0))]);
    assert_eq!(
        first,
        TickOutcome::Blocked,
        "one point is not worth a switch"
    );
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn consume_first_gets_the_same_anti_flap_guard() {
    let h = fleet(3, |s| s.strategy = "consume-first".into());
    let outcome = h.tick_with_usage(&[
        ("1", u7(96.0, 50.0, R_LATEST)),
        ("2", u7(95.0, 50.0, R_SOON)),
        ("3", u7(100.0, 50.0, R_LATER)),
    ]);
    assert_eq!(
        outcome,
        TickOutcome::Blocked,
        "consume-first skipped the escape's margin"
    );
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn the_margin_is_capped_at_spent_headroom_points() {
    // 13-points-moves, 12.9-points-holds.
    for (peer, moves) in [(87.0, true), (87.1, false)] {
        let h = fleet(2, |s| s.threshold = 80.0);
        let outcome = h.tick_with_usage(&[("1", pct(90.0)), ("2", pct(peer))]);
        assert_eq!(outcome == TickOutcome::Switched, moves, "peer {peer}");
        assert_eq!(h.active_number(), Some(if moves { 2 } else { 1 }));
    }
}

#[test]
fn a_recovered_account_clears_the_bar_at_the_capped_margin() {
    // above-cap, below-cap.
    let cases = [
        ([95.0, 85.0, 92.0], [81.0, 90.0, 87.0]),
        ([98.5, 97.0, 99.0], [95.5, 98.0, 96.0]),
    ];
    for (departure, recovery) in cases {
        let h = fleet(3, |s| s.threshold = 80.0);
        let view = |p: [f64; 3]| [("1", pct(p[0])), ("2", pct(p[1])), ("3", pct(p[2]))];
        assert_eq!(h.tick_with_usage(&view(departure)), TickOutcome::Switched);
        assert_eq!(h.active_number(), Some(2));
        h.advance(400.0);
        let outcome = h.tick_with_usage(&view(recovery));
        assert_eq!(outcome, TickOutcome::Switched, "{departure:?}");
        assert_eq!(h.active_number(), Some(1), "{departure:?}");
    }
}

#[test]
fn below_the_cap_the_ratio_decides() {
    // double-moves, under-double-holds.
    for (peer, moves) in [(98.0, true), (98.1, false)] {
        let h = EngineHarness::standard();
        let outcome = h.tick_with_usage(&[("1", pct(99.0)), ("2", pct(peer)), ("3", pct(100.0))]);
        assert_eq!(outcome == TickOutcome::Switched, moves, "peer {peer}");
        assert_eq!(h.active_number(), Some(if moves { 2 } else { 1 }));
    }
}

#[test]
fn at_limit_trigger_still_ignores_the_landing_rule() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(100.0, &at(&h, 60.0))),
        ("2", pct_at(30.0, &at(&h, 86400.0))),
        ("3", pct_at(95.0, &at(&h, 120.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(first_switch(&h).0, "at-limit");
}

// -- TestAllAboveRoomIsDistanceToTheLimit ------------------------------------------

fn lined_fleet(
    lines: &[(&str, f64)],
    n: i64,
    edit: impl FnOnce(&mut AutoSwitchSettings),
) -> EngineHarness {
    let mut h = fleet(n, edit);
    for (num, line) in lines {
        h.sw.set_account_threshold(num, Some(&json!(line))).unwrap();
    }
    h.rebuild(false);
    h
}

#[test]
fn a_higher_line_does_not_make_a_fuller_account_roomier() {
    // 96% on a 95 line (raw room 4) against 85% on an 80 line (room 15).
    let h = lined_fleet(&[("2", 95.0), ("3", 80.0)], 3, |_| {});
    let now = h.now();
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(99.0, &iso_at(now + 3.0 * 3600.0))),
        ("2", pct_at(96.0, &iso_at(now + 600.0))),
        ("3", pct_at(85.0, &iso_at(now + 4.5 * 3600.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn a_weekly_line_does_not_make_a_weekly_window_roomier() {
    let h = lined_fleet(&[], 3, |s| {
        s.threshold = 85.0;
        s.weekly_threshold = Some(97.0);
    });
    let now = h.now();
    let outcome = h.tick_with_usage(&[
        (
            "1",
            u57(99.0, Some(&iso_at(now + 3.0 * 3600.0)), 10.0, None),
        ),
        ("2", u57(10.0, None, 98.0, Some(&iso_at(now + 600.0)))),
        (
            "3",
            u57(91.0, Some(&iso_at(now + 4.5 * 3600.0)), 10.0, None),
        ),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn a_room_tie_reads_the_fullest_windows_reset() {
    let h = lined_fleet(&[], 3, |s| {
        s.threshold = 85.0;
        s.weekly_threshold = Some(97.0);
    });
    let now = h.now();
    let outcome = h.tick_with_usage(&[
        (
            "1",
            u57(
                100.0,
                Some(&iso_at(now + 4.0 * 3600.0)),
                50.0,
                Some(&iso_at(now + 5.0 * 86400.0)),
            ),
        ),
        (
            "2",
            u57(
                95.0,
                Some(&iso_at(now + 600.0)),
                98.0,
                Some(&iso_at(now + 3.0 * 86400.0)),
            ),
        ),
        (
            "3",
            u57(
                98.0,
                Some(&iso_at(now + 7200.0)),
                10.0,
                Some(&iso_at(now + 6.0 * 86400.0)),
            ),
        ),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn the_margin_is_measured_on_room_not_line_headroom() {
    let h = lined_fleet(&[("1", 95.0)], 2, |_| {});
    let outcome = h.tick_with_usage(&[("1", pct(97.0)), ("2", pct(94.0))]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn an_at_limit_escape_ranks_by_room_under_per_account_lines() {
    let h = lined_fleet(&[("2", 95.0), ("3", 80.0)], 3, |_| {});
    let outcome = h.tick_with_usage(&[("1", pct(100.0)), ("2", pct(96.0)), ("3", pct(85.0))]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_switch(&h).0, "at-limit");
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn a_failover_ranks_by_room_under_per_account_lines() {
    let h = lined_fleet(&[("2", 95.0), ("3", 80.0)], 3, |_| {});
    let mut outcome = TickOutcome::Error;
    for _ in 0..3 {
        outcome = h.tick_with_usage(&[("1", U::None), ("2", pct(96.0)), ("3", pct(85.0))]);
        h.advance(60.0);
    }
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_switch(&h).0, "failover");
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn an_escape_reads_each_windows_own_line() {
    // Account 2's weekly 93% is under its 97 line, so the escape ranks the
    // ordinary way, by line headroom.
    let h = lined_fleet(&[], 3, |s| {
        s.threshold = 85.0;
        s.weekly_threshold = Some(97.0);
    });
    let outcome = h.tick_with_usage(&[
        ("1", u7n(100.0, 10.0)),
        ("2", u7n(5.0, 93.0)),
        ("3", u7n(90.0, 10.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_switch(&h).0, "at-limit");
    assert_eq!(h.active_number(), Some(2));
}

// -- TestASoonerResetNeverBuysAMove --------------------------------------------------

#[test]
fn a_sooner_reset_on_less_room_does_not_move() {
    type Shape = fn(&dyn Fn(f64) -> String) -> Vec<(&'static str, U)>;
    let shapes: [(&str, Shape); 5] = [
        ("minutes-away", |at| {
            vec![
                ("1", pct_at(91.0, &at(7200.0))),
                ("2", pct_at(94.0, &at(1800.0))),
                ("3", pct_at(98.0, &at(480.0))),
            ]
        }),
        ("days-away", |at| {
            vec![
                ("1", pct_at(91.0, &at(109.0 * 3600.0))),
                ("2", pct_at(94.0, &at(80.0 * 3600.0))),
                ("3", pct_at(98.0, &at(50.0 * 3600.0))),
            ]
        }),
        ("weekly-bound-active", |at| {
            vec![
                ("1", u7(10.0, 96.0, &at(109.0 * 3600.0))),
                ("2", pct_at(98.0, &at(480.0))),
                ("3", pct_at(99.0, &at(90.0 * 3600.0))),
            ]
        }),
        ("unknown-active-reset", |at| {
            vec![
                ("1", pct(91.0)),
                ("2", pct_at(98.0, &at(80.0 * 3600.0))),
                ("3", pct_at(99.0, &at(50.0 * 3600.0))),
            ]
        }),
        ("spent-band", |at| {
            vec![
                ("1", pct_at(97.5, &at(500.0 * 3600.0))),
                ("2", pct_at(98.0, &at(490.0 * 3600.0))),
                ("3", pct(100.0)),
            ]
        }),
    ];
    for (id, shape) in shapes {
        let h = EngineHarness::standard();
        let now = h.now();
        let view = shape(&|s| iso_at(now + s));
        let outcome = h.tick_with_usage(&view);
        assert_eq!(h.active_number(), Some(1), "{id}");
        assert_ne!(outcome, TickOutcome::Switched, "{id}");
    }
}

#[test]
fn a_peer_with_real_headroom_wins_whatever_its_reset() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(97.0, &at(&h, 50.0 * 3600.0))),
        ("2", pct_at(91.0, &at(&h, 109.0 * 3600.0))),
        ("3", pct_at(98.0, &at(&h, 60.0 * 3600.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn an_unreadable_peer_does_not_veto_the_escape() {
    // A sentinel row has no headroom and must not keep the landing rule on.
    let h = EngineHarness::new();
    for (n, e) in [
        (1, "a@example.com"),
        (2, "b@example.com"),
        (3, "c@example.com"),
        (4, "d@example.com"),
    ] {
        h.seed(n, e);
    }
    h.make_live("a@example.com", 1);
    let outcome = h.tick_with_usage(&[
        ("1", pct_at(99.0, &at(&h, 109.0 * 3600.0))),
        ("2", pct_at(95.0, &at(&h, 80.0 * 3600.0))),
        ("3", pct_at(99.0, &at(&h, 50.0 * 3600.0))),
        ("4", U::sentinel(USAGE_TOKEN_EXPIRED)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

// -- TestAHeadroomTieTakesTheSoonerReset ---------------------------------------------

#[test]
fn equal_headroom_takes_the_sooner_reset() {
    let h = EngineHarness::standard();
    let out = h.tick_with_usage(&[
        ("1", pct_at(96.0, &at(&h, 300.0 * 3600.0))),
        ("2", pct_at(92.0, &at(&h, 500.0 * 3600.0))),
        ("3", pct_at(92.0, &at(&h, 5.0 * 3600.0))),
    ]);
    assert_eq!(out, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}
