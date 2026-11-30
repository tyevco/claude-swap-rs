//! `TestDecisionTable` and `TestIdleHold` (tests/test_autoswitch.py), plus a
//! first real-collector check.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::autoswitch::testkit::{EngineHarness, U, iso_at, usage};
use crate::autoswitch::{EventKind, IDLE_HOLD_MAX_S, NO_RESET_FALLBACK_S, TickOutcome};
use crate::json_output::{USAGE_FOREIGN_CREDENTIAL, USAGE_TOKEN_EXPIRED};
use crate::usage_store::UsageEntry;

fn entries(pairs: Vec<(&str, UsageEntry)>) -> BTreeMap<String, UsageEntry> {
    pairs.into_iter().map(|(n, e)| (n.to_owned(), e)).collect()
}

fn fresh(value: Value, now: f64) -> UsageEntry {
    UsageEntry {
        last_good: Some(value),
        fetched_at: Some(now),
        age_s: Some(0.0),
        ..Default::default()
    }
}

/// The first `switch` event's trigger.
fn first_trigger(h: &EngineHarness) -> String {
    h.switches().first().expect("a switch event").0.clone()
}

fn all_exhausted(h: &EngineHarness) -> Option<Option<String>> {
    h.events().into_iter().find_map(|e| match e.kind {
        EventKind::AllExhausted { earliest_reset_at } => Some(earliest_reset_at),
        _ => None,
    })
}

fn set_last_switch_at(h: &EngineHarness, at: f64) {
    h.engine
        .mutate_state(|s| {
            s.insert("lastSwitchAt".into(), json!(at));
        })
        .unwrap();
}

fn unknown() -> Vec<(&'static str, U)> {
    vec![("1", U::None), ("2", U::pct(10.0)), ("3", U::pct(50.0))]
}

fn held() -> Vec<(&'static str, U)> {
    vec![
        ("1", U::sentinel(USAGE_TOKEN_EXPIRED)),
        ("2", U::pct(10.0)),
        ("3", U::pct(20.0)),
    ]
}

/// No `active-idle` among the last two events.
fn last_two_not_idle(h: &EngineHarness) -> bool {
    let events = h.events();
    events[events.len().saturating_sub(2)..]
        .iter()
        .all(|e| e.reason() != Some("active-idle"))
}

// -- TestDecisionTable --------------------------------------------------------

#[test]
fn below_threshold_is_no_action() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(50.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(10.0)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

#[test]
fn over_threshold_switches_to_max_headroom() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(40.0)),
        ("3", U::pct(20.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.events());
    assert_eq!(h.active_number(), Some(3));
    let switch = h
        .events()
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::Switch { trigger, to, .. } => Some((trigger, to)),
            _ => None,
        })
        .unwrap();
    assert_eq!(switch.0, "proactive");
    assert_eq!(
        switch.1,
        Some(json!({"number": 3, "email": "c@example.com"}))
    );
    assert_eq!(h.state()["lastSwitchTo"], "3");
}

#[test]
fn no_active_account() {
    let h = EngineHarness::new();
    assert_eq!(h.engine.tick(), TickOutcome::NoAction);
    assert_eq!(h.reasons(), vec!["no-active-account"]);
}

#[test]
fn hysteresis_margin_blocks_marginal_candidates() {
    // 95 -> 86 is only 9 better than the 10-point margin. Failing the margin
    // is NOT exhaustion: no all-exhausted, no reset-sleep, normal cadence.
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(86.0)),
        ("3", U::pct(88.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.active_number(), Some(1));
    assert!(all_exhausted(&h).is_none());
    assert_eq!(h.reasons(), vec!["no-qualifying-candidate"]);
    assert_eq!(h.engine.runtime().sleep_until_ts, None);
    assert!(h.engine.next_delay(outcome) <= 1.1 * h.settings.interval_seconds);
}

#[test]
fn issue_115_strictly_better_candidate_switches() {
    // Active bound by 5h (99%), candidate bound by 7d (89%): 89 < 90 and
    // 99 - 89 >= 10.
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        (
            "1",
            U::val(json!({"five_hour": {"pct": 99.0}, "seven_day": {"pct": 24.0}})),
        ),
        (
            "2",
            U::val(json!({"five_hour": {"pct": 3.0}, "seven_day": {"pct": 89.0}})),
        ),
        (
            "3",
            U::val(json!({"five_hour": {"pct": 95.0}, "seven_day": {"pct": 10.0}})),
        ),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_trigger(&h), "proactive");
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn proactive_never_lands_at_or_over_threshold() {
    // threshold 80, hysteresis 15: 85% is over the line; the 79% peer keeps
    // this out of the all-above regime and misses the margin itself.
    let h = EngineHarness::standard_with(|s| {
        s.threshold = 80.0;
        s.hysteresis_pct = 15.0;
    });
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(90.0)),
        ("2", U::pct(85.0)),
        ("3", U::pct(79.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["no-qualifying-candidate"]);
}

#[test]
fn stable_landing_does_not_switch_back() {
    // Cooldown off: after 99 -> 89 the old account (99%) can never beat the
    // new active (89%); the move is one-way.
    let h = EngineHarness::with(|s| s.cooldown_seconds = 0.0);
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    let usage = [
        (
            "1",
            U::val(json!({"five_hour": {"pct": 99.0}, "seven_day": {"pct": 24.0}})),
        ),
        (
            "2",
            U::val(json!({"five_hour": {"pct": 3.0}, "seven_day": {"pct": 89.0}})),
        ),
    ];
    assert_eq!(h.tick_with_usage(&usage), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    h.advance(60.0);
    assert_eq!(h.tick_with_usage(&usage), TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

#[test]
fn mixed_unknown_and_exhausted_is_not_all_exhausted() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct_at(100.0, "2026-07-03T12:00:00Z")),
        ("3", U::None),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert!(all_exhausted(&h).is_none());
    assert_eq!(h.reasons(), vec!["no-qualifying-candidate"]);
    assert_eq!(h.engine.runtime().sleep_until_ts, None);
    assert!(h.engine.next_delay(outcome) <= 1.1 * h.settings.interval_seconds);
}

#[test]
fn stale_beyond_trust_blocks_all_exhausted() {
    // One candidate exhausted on trusted-stale data, the other aged past
    // every trust window: it could be viable, so no long reset-sleep.
    let h = EngineHarness::standard();
    let now = h.now();
    let reset = "2026-07-05T12:00:00Z";
    let outcome = h.tick_with_entries(entries(vec![
        ("1", fresh(usage(95.0, None), now)),
        (
            "2",
            UsageEntry {
                last_good: Some(usage(100.0, Some(reset))),
                fetched_at: Some(now - 400.0),
                age_s: Some(400.0),
                consecutive_failures: 1,
                trust_extended: true,
                ..Default::default()
            },
        ),
        (
            "3",
            UsageEntry {
                last_good: Some(usage(10.0, None)),
                fetched_at: Some(now - 400.0),
                age_s: Some(400.0),
                ..Default::default()
            },
        ),
    ]));
    assert_eq!(outcome, TickOutcome::Blocked);
    assert!(all_exhausted(&h).is_none());
    assert_eq!(h.reasons(), vec!["no-qualifying-candidate"]);
}

#[test]
fn trusted_stale_exhausted_set_still_fires_all_exhausted() {
    let h = EngineHarness::standard();
    let now = h.now();
    let reset = "2026-07-05T12:00:00Z";
    let stale_exhausted = UsageEntry {
        last_good: Some(usage(100.0, Some(reset))),
        fetched_at: Some(now - 400.0),
        age_s: Some(400.0),
        consecutive_failures: 1,
        trust_extended: true,
        ..Default::default()
    };
    let outcome = h.tick_with_entries(entries(vec![
        ("1", fresh(usage(95.0, None), now)),
        ("2", stale_exhausted.clone()),
        ("3", stale_exhausted),
    ]));
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(all_exhausted(&h), Some(Some(reset.to_owned())));
}

#[test]
fn cooldown_suppresses_proactive() {
    let h = EngineHarness::standard();
    set_last_switch_at(&h, h.now() - 10.0);
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(10.0)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.reasons(), vec!["cooldown"]);
}

#[test]
fn at_limit_bypasses_cooldown() {
    let h = EngineHarness::standard();
    set_last_switch_at(&h, h.now() - 10.0);
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(100.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(50.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_trigger(&h), "at-limit");
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn cooldown_expires() {
    let h = EngineHarness::standard();
    set_last_switch_at(&h, h.now());
    h.advance(400.0); // past the 300 s default cooldown
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(50.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
}

#[test]
fn unknown_active_usage_waits_then_fails_over() {
    let h = EngineHarness::standard();
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::NoAction);
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::NoAction);
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::Switched);
    assert_eq!(first_trigger(&h), "failover");
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn unhealthy_count_survives_a_fresh_engine_per_tick() {
    // `auto --once` builds a new engine every invocation.
    let mut h = EngineHarness::standard();
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::NoAction);
    assert_eq!(h.state()["unhealthyTicks"], 1);
    h.rebuild(false);
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::NoAction);
    h.rebuild(false);
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn idle_hold_clock_survives_a_fresh_engine_per_tick() {
    let mut h = EngineHarness::standard();
    h.tick_with_usage(&held());
    h.advance(IDLE_HOLD_MAX_S + 1.0);
    h.rebuild(false);
    assert_eq!(h.tick_with_usage(&held()), TickOutcome::NoAction);
    assert_eq!(h.state()["unhealthyTicks"], 1);
    assert!(last_two_not_idle(&h));
}

#[test]
fn persisted_count_ignored_for_another_account_or_stale_tick() {
    let mut h = EngineHarness::standard();
    h.tick_with_usage(&unknown());
    h.tick_with_usage(&unknown());
    assert_eq!(h.state()["unhealthyTicks"], 2);
    h.advance(2.0 * IDLE_HOLD_MAX_S + 1.0);
    h.rebuild(false);
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::NoAction);
    assert_eq!(h.state()["unhealthyTicks"], 1);
    h.engine
        .mutate_state(|s| {
            s.insert("healthAccount".into(), json!("2"));
        })
        .unwrap();
    h.rebuild(false);
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::NoAction);
    assert_eq!(h.state()["unhealthyTicks"], 1);
}

#[test]
fn count_built_on_one_account_is_not_saved_under_the_next() {
    let mut h = EngineHarness::standard();
    let unknown = [("1", U::None), ("2", U::None), ("3", U::pct(50.0))];
    h.tick_with_usage(&unknown);
    h.tick_with_usage(&unknown);
    assert_eq!(h.state()["unhealthyTicks"], 2);
    // Same engine, the active account changes from 1 to 2 (by hand).
    h.make_live("b@example.com", 2);
    assert_eq!(h.tick_with_usage(&unknown), TickOutcome::NoAction);
    let state = h.state();
    assert_eq!(state["healthAccount"], "2");
    assert_eq!(state["unhealthyTicks"], 1);
    h.rebuild(false);
    assert_eq!(h.tick_with_usage(&unknown), TickOutcome::NoAction);
    assert_eq!(h.state()["unhealthyTicks"], 2);
}

#[test]
fn no_active_tick_keeps_the_health_context() {
    let h = EngineHarness::standard();
    h.tick_with_usage(&unknown());
    h.tick_with_usage(&unknown());
    // A tick that finds no managed active account (Python patches
    // `current_account_number` to None): an unmanaged live login does it.
    h.make_live("stranger@example.com", 9);
    h.tick_with_usage(&unknown());
    h.make_live("a@example.com", 1);
    assert_eq!(h.engine.runtime().health_account.as_deref(), Some("1"));
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::Switched);
}

#[test]
fn dry_run_loop_reaches_would_failover_on_unknown_usage() {
    let mut h = EngineHarness::standard();
    h.rebuild(true);
    for _ in 0..2 {
        assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::NoAction);
    }
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
    assert!(!h.state().contains_key("unhealthyTicks"));
}

#[test]
fn dry_run_idle_hold_clock_survives_ticks() {
    let mut h = EngineHarness::standard();
    h.rebuild(true);
    h.tick_with_usage(&held());
    h.advance(IDLE_HOLD_MAX_S + 1.0);
    assert_eq!(h.tick_with_usage(&held()), TickOutcome::NoAction);
    assert!(last_two_not_idle(&h));
}

#[test]
fn loop_progress_survives_a_long_gap_between_ticks() {
    let h = EngineHarness::standard();
    h.tick_with_usage(&unknown());
    h.tick_with_usage(&unknown());
    h.advance(3.0 * IDLE_HOLD_MAX_S);
    assert_eq!(h.tick_with_usage(&unknown()), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn healthy_reading_clears_persisted_counters() {
    let h = EngineHarness::standard();
    h.tick_with_usage(&[("1", U::None), ("2", U::pct(10.0)), ("3", U::pct(10.0))]);
    h.tick_with_usage(&[
        ("1", U::pct(50.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(10.0)),
    ]);
    let state = h.state();
    assert!(!state.contains_key("unhealthyTicks"));
    assert!(!state.contains_key("idleHoldSince"));
}

#[test]
fn known_active_usage_resets_unhealthy_counter() {
    let h = EngineHarness::standard();
    let unknown = [("1", U::None), ("2", U::pct(10.0)), ("3", U::pct(10.0))];
    let healthy = [
        ("1", U::pct(50.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(10.0)),
    ];
    h.tick_with_usage(&unknown);
    h.tick_with_usage(&unknown);
    h.tick_with_usage(&healthy); // resets the counter
    assert_eq!(h.tick_with_usage(&unknown), TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn all_candidates_unknown_is_no_comparison() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::None), ("3", U::None)]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.reasons(), vec!["no-comparison"]);
}

#[test]
fn tie_resolves_to_earliest_slot() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(30.0)),
        ("3", U::pct(30.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn candidate_not_better_than_active_is_skipped() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(91.0)),
        ("2", U::pct(95.0)),
        ("3", U::pct(99.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn at_limit_escapes_hysteresis_bar() {
    // At-limit is an escape: any account with real headroom beats a blocked one.
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(100.0)),
        ("2", U::pct(85.0)),
        ("3", U::pct(97.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_trigger(&h), "at-limit");
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn at_limit_never_targets_another_at_limit_account() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(100.0)),
        ("2", U::pct(100.0)),
        ("3", U::pct(100.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn failover_ignores_hysteresis_bar() {
    let h = EngineHarness::standard();
    let usage = [("1", U::None), ("2", U::pct(85.0)), ("3", U::pct(100.0))];
    h.tick_with_usage(&usage);
    h.tick_with_usage(&usage);
    assert_eq!(h.tick_with_usage(&usage), TickOutcome::Switched);
    assert_eq!(first_trigger(&h), "failover");
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn unmanaged_live_login_is_never_touched() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    // A login cswap doesn't manage.
    h.make_live("stranger@example.com", 9);
    let live = h.base.home.join(".claude").join(".credentials.json");
    let before = std::fs::read_to_string(&live).unwrap();
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.reasons(), vec!["unmanaged-active-account"]);
    assert_eq!(std::fs::read_to_string(&live).unwrap(), before);
}

#[test]
fn all_exhausted_carries_earliest_reset() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(100.0, "2026-07-03T12:00:00Z")),
        ("2", U::pct_at(100.0, "2026-07-03T10:30:00Z")),
        ("3", U::pct_at(100.0, "2026-07-03T11:00:00Z")),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(
        all_exhausted(&h),
        Some(Some("2026-07-03T10:30:00Z".to_owned()))
    );
    assert!(h.engine.runtime().sleep_until_ts.is_some());
}

#[test]
fn all_exhausted_ignores_non_future_reset() {
    for offset in [-60.0, 0.0] {
        let h = EngineHarness::standard();
        let reset = iso_at(h.now() + offset);
        let outcome = h.tick_with_usage(&[
            ("1", U::pct_at(100.0, &reset)),
            ("2", U::pct_at(100.0, &reset)),
            ("3", U::pct_at(100.0, &reset)),
        ]);
        assert_eq!(outcome, TickOutcome::Blocked);
        assert_eq!(all_exhausted(&h), Some(None));
        assert_eq!(h.engine.runtime().sleep_until_ts, None);
        assert_eq!(h.engine.next_delay(outcome), NO_RESET_FALLBACK_S);
    }
}

// -- TestIdleHold -------------------------------------------------------------
// The active token expired while Claude Code owns it: hold, don't fail over.

#[test]
fn token_expired_holds_instead_of_failover() {
    let h = EngineHarness::standard();
    for _ in 0..6 {
        // far past unhealthy_ticks (3)
        assert_eq!(h.tick_with_usage(&held()), TickOutcome::NoAction);
        h.advance(60.0);
    }
    assert_eq!(h.active_number(), Some(1));
    assert!(h.switches().is_empty());
    let reasons: std::collections::BTreeSet<String> = h.reasons().into_iter().collect();
    assert_eq!(reasons, ["active-idle".to_owned()].into());
    assert_eq!(h.engine.runtime().unhealthy_ticks, 0);
}

#[test]
fn idle_hold_slows_cadence() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&held());
    assert_eq!(outcome, TickOutcome::NoAction);
    assert!(h.engine.next_delay(outcome) >= NO_RESET_FALLBACK_S);
}

#[test]
fn idle_hold_cap_escalates_to_failover() {
    let h = EngineHarness::standard();
    assert_eq!(h.tick_with_usage(&held()), TickOutcome::NoAction);
    h.advance(IDLE_HOLD_MAX_S + 1.0);
    // Past the cap the sentinel counts as unhealthy again.
    assert_eq!(h.tick_with_usage(&held()), TickOutcome::NoAction);
    assert_eq!(h.tick_with_usage(&held()), TickOutcome::NoAction);
    assert_eq!(h.tick_with_usage(&held()), TickOutcome::Switched);
    assert_eq!(first_trigger(&h), "failover");
}

#[test]
fn recovery_resets_the_hold_clock() {
    let h = EngineHarness::standard();
    let healthy = [
        ("1", U::pct(50.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(20.0)),
    ];
    h.tick_with_usage(&held());
    h.advance(IDLE_HOLD_MAX_S - 60.0);
    h.tick_with_usage(&healthy); // user came back; token refreshed
    h.advance(120.0);
    // A new expiry long after: the hold clock restarted, so still held.
    assert_eq!(h.tick_with_usage(&held()), TickOutcome::NoAction);
    assert_eq!(h.engine.runtime().unhealthy_ticks, 0);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn plain_fetch_failure_still_counts_unhealthy() {
    // An unknown reading is NOT the idle sentinel.
    let h = EngineHarness::standard();
    h.tick_with_usage(&held());
    let unknown = [("1", U::None), ("2", U::pct(10.0)), ("3", U::pct(20.0))];
    assert_eq!(h.tick_with_usage(&unknown), TickOutcome::NoAction);
    assert_eq!(h.engine.runtime().unhealthy_ticks, 1);
    assert_eq!(h.engine.runtime().idle_hold_since, None);
}

#[test]
fn foreign_credential_sentinel_fails_over_instead_of_holding() {
    // Holding would preserve the drift; the failover switch stashes the
    // foreign credential and restores the slot's backup.
    let h = EngineHarness::standard();
    let foreign = [
        ("1", U::sentinel(USAGE_FOREIGN_CREDENTIAL)),
        ("2", U::pct(10.0)),
        ("3", U::pct(20.0)),
    ];
    assert_eq!(h.tick_with_usage(&foreign), TickOutcome::NoAction);
    assert_eq!(h.tick_with_usage(&foreign), TickOutcome::NoAction);
    assert_eq!(h.tick_with_usage(&foreign), TickOutcome::Switched);
    assert_eq!(first_trigger(&h), "failover");
    assert_eq!(h.engine.runtime().idle_hold_since, None);
}
