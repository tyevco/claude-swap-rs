//! `tests/test_autoswitch.py`: `TestTheReleasePredicateOneStateShapePerTest`,
//! `TestASpentFleetRanksByRoomToo`, `TestEscapeBeforeTheLimitLands`,
//! `TestReviewFindings202`, `TestFreshenRoutesThroughGate`,
//! `TestWeeklyThreshold`, `TestHeaderProbeReadings`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::autoswitch::testkit::{EngineHarness, T0, U, entry_for, iso_at, usage};
use crate::autoswitch::{
    AutoSwitchEvent, EventKind, Headroom, Reading, State, TickOutcome, Usage, binding_recovery_ts,
};
use crate::oauth::{RefreshOutcome, USAGE_SOURCE_HEADERS};
use crate::settings::AutoSwitchSettings;
use crate::switcher::PollInputs;

const R_SOON: &str = "2024-01-05T00:00:00Z";
const R_LATER: &str = "2024-01-08T00:00:00Z";
const R_LATEST: &str = "2024-01-10T00:00:00Z";

/// `_usage7(pct5, pct7, reset7)`.
fn usage7(pct5: f64, pct7: f64, reset7: Option<&str>) -> Value {
    let mut seven = json!({"pct": pct7});
    if let Some(r) = reset7 {
        seven["resets_at"] = json!(r);
    }
    json!({"five_hour": {"pct": pct5}, "seven_day": seven})
}

fn u7(pct5: f64, pct7: f64) -> U {
    U::val(usage7(pct5, pct7, None))
}

/// `_model_usage(five_h, fable)`.
fn model_usage(five_h: f64, fable: f64) -> Value {
    json!({
        "five_hour": {"pct": five_h},
        "seven_day": {"pct": 0.0},
        "scoped": [{"name": "Fable", "pct": fable}],
    })
}

/// `_header_usage(**windows)`: a setup-token header-probe reading.
fn header_usage(windows: Value) -> Value {
    let mut v = windows;
    v["source"] = json!(USAGE_SOURCE_HEADERS);
    v
}

/// `_at(harness, seconds)`.
fn at(h: &EngineHarness, seconds: f64) -> String {
    iso_at(h.now() + seconds)
}

fn usage_map(pairs: &[(&str, Option<Value>)]) -> Usage {
    pairs
        .iter()
        .map(|(n, v)| {
            (
                (*n).to_owned(),
                v.clone().map_or(Reading::Unknown, Reading::Usage),
            )
        })
        .collect()
}

fn headroom_map(pairs: &[(&str, Option<f64>)]) -> Headroom {
    pairs.iter().map(|(n, h)| ((*n).to_owned(), *h)).collect()
}

fn state_of(v: Value) -> State {
    v.as_object().unwrap().clone()
}

fn details(h: &EngineHarness) -> Vec<String> {
    h.events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::NoSwitch { detail, .. } => Some(detail),
            _ => None,
        })
        .collect()
}

fn first_poll(h: &EngineHarness) -> AutoSwitchEvent {
    h.events()
        .into_iter()
        .find(|e| matches!(e.kind, EventKind::Poll { .. }))
        .unwrap()
}

fn first_trigger(h: &EngineHarness) -> String {
    h.switches().first().unwrap().0.clone()
}

// ---------------------------------------------------------------------------
// TestTheReleasePredicateOneStateShapePerTest

fn failover_state() -> State {
    state_of(json!({"lastSwitchFrom": "2", "leftHeadroom": null, "leftRecoveryAt": null}))
}

fn recovered(
    h: &EngineHarness,
    state: &State,
    usage: &Usage,
    headroom: &Headroom,
    active: Option<f64>,
) -> bool {
    h.engine.left_account_recovered(
        state,
        usage,
        headroom,
        active,
        &h.settings,
        h.now(),
        None,
        None,
        None,
    )
}

#[test]
fn failover_peer_readable_dominant_and_changed_releases() {
    let h = EngineHarness::standard();
    assert!(recovered(
        &h,
        &failover_state(),
        &usage_map(&[("2", Some(usage(85.0, None)))]),
        &headroom_map(&[("2", Some(15.0))]),
        Some(2.0),
    ));
}

#[test]
fn the_failover_floor_moves_with_the_users_threshold() {
    let usage = usage_map(&[("2", Some(usage(65.0, None)))]);
    let headroom = headroom_map(&[("2", Some(35.0))]);
    for (threshold, expected) in [(60.0, false), (71.0, true)] {
        let h = EngineHarness::with(|s| s.threshold = threshold);
        h.seed(1, "a@example.com");
        h.seed(2, "b@example.com");
        h.make_live("a@example.com", 1);
        assert_eq!(
            recovered(&h, &failover_state(), &usage, &headroom, Some(2.0)),
            expected,
            "threshold {threshold}"
        );
    }
}

#[test]
fn failover_peer_frozen_active_burning_holds() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    let mut outcome = TickOutcome::Error;
    for _ in 0..3 {
        outcome = h.tick_with_usage(&[
            ("1", U::None),
            ("2", U::pct_at(4.0, &at(&h, 400.0 * 3600.0))),
        ]);
        h.advance(60.0);
    }
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.events());
    assert_eq!(h.active_number(), Some(2));

    h.advance(301.0);
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(96.0, &at(&h, 500.0 * 3600.0))),
        ("2", U::pct_at(98.2, &at(&h, 400.0 * 3600.0))),
    ]);
    assert_ne!(outcome, TickOutcome::Switched);
}

#[test]
fn failover_peer_still_poor_holds() {
    let h = EngineHarness::standard();
    assert!(!recovered(
        &h,
        &failover_state(),
        &usage_map(&[("2", Some(usage(95.0, None)))]),
        &headroom_map(&[("2", Some(5.0))]),
        Some(2.0),
    ));
}

#[test]
fn failover_peer_still_unreadable_holds() {
    let h = EngineHarness::standard();
    assert!(!recovered(
        &h,
        &failover_state(),
        &usage_map(&[("2", None)]),
        &headroom_map(&[("2", None)]),
        Some(2.0),
    ));
}

#[test]
fn ordinary_departure_weekly_bound_peer_that_recovered_releases() {
    let h = EngineHarness::standard();
    let state = state_of(json!({
        "lastSwitchFrom": "2",
        "leftHeadroom": 4.0,
        "leftRecoveryAt": h.now() + 3600.0,
    }));
    assert!(recovered(
        &h,
        &state,
        &usage_map(&[("2", Some(usage(96.0, Some(&at(&h, 60.0)))))]),
        &headroom_map(&[("2", Some(4.0))]),
        Some(8.0),
    ));
}

#[test]
fn pre_upgrade_record_keys_absent_releases() {
    let h = EngineHarness::standard();
    assert!(recovered(
        &h,
        &state_of(json!({"lastSwitchFrom": "2"})),
        &usage_map(&[("2", Some(usage(96.0, None)))]),
        &headroom_map(&[("2", Some(4.0))]),
        Some(2.0),
    ));
}

#[test]
fn at_limit_escape_still_works() {
    let h = EngineHarness::standard();
    let state = state_of(json!({"lastSwitchFrom": "2"}));
    let headroom = headroom_map(&[("1", Some(0.0)), ("2", Some(100.0))]);
    let usage = usage_map(&[
        ("1", Some(usage(100.0, None))),
        ("2", Some(usage(0.0, None))),
    ]);
    for active in [Some(0.0), None] {
        for rec in [true, false] {
            assert_eq!(
                h.engine.no_return_account(
                    "at-limit",
                    &state,
                    &headroom,
                    active,
                    rec,
                    &h.settings,
                    None,
                    &usage,
                    None
                ),
                None
            );
        }
    }
}

// ---------------------------------------------------------------------------
// TestASpentFleetRanksByRoomToo

#[test]
fn an_even_spent_fleet_stays_put() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(99.0, &at(&h, 109.0 * 3600.0))),
        ("2", U::pct_at(99.0, &at(&h, 80.0 * 3600.0))),
        ("3", U::pct_at(99.0, &at(&h, 50.0 * 3600.0))),
    ]);
    assert_ne!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn real_headroom_still_beats_a_sooner_reset() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(98.0, &at(&h, 109.0 * 3600.0))),
        ("2", U::pct_at(90.0, &at(&h, 80.0 * 3600.0))),
        ("3", U::pct_at(99.0, &at(&h, 50.0 * 3600.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn a_spent_fleet_takes_the_most_room() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(99.5, &at(&h, 300.0 * 3600.0))),
        ("2", U::pct_at(99.5, &at(&h, 10.0 * 3600.0))),
        ("3", U::pct_at(99.0, &at(&h, 500.0 * 3600.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

// ---------------------------------------------------------------------------
// TestEscapeBeforeTheLimitLands

#[test]
fn at_99_the_proactive_path_already_escapes() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(99.0, &at(&h, 109.0 * 3600.0))),
        ("2", U::pct_at(70.0, &at(&h, 80.0 * 3600.0))),
        ("3", U::pct_at(100.0, &at(&h, 50.0 * 3600.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(first_trigger(&h), "proactive");
}

#[test]
fn at_99_with_only_spent_peers_it_holds() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(99.0, &at(&h, 109.0 * 3600.0))),
        ("2", U::pct_at(100.0, &at(&h, 80.0 * 3600.0))),
        ("3", U::pct_at(100.0, &at(&h, 50.0 * 3600.0))),
    ]);
    assert_ne!(outcome, TickOutcome::Switched);
}

#[test]
fn below_the_brink_the_ordinary_rules_still_decide() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(50.0, &at(&h, 109.0 * 3600.0))),
        ("2", U::pct_at(45.0, &at(&h, 80.0 * 3600.0))),
        ("3", U::pct_at(40.0, &at(&h, 50.0 * 3600.0))),
    ]);
    assert_ne!(outcome, TickOutcome::Switched);
}

// ---------------------------------------------------------------------------
// TestReviewFindings202

#[test]
fn a_short_interval_is_never_lengthened() {
    let mut h = EngineHarness::standard();
    h.reconfigure(|s| s.interval_seconds = 15.0);
    let num = h.sw.current_account_number().unwrap().unwrap();
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |e, fetch, scheduled| {
            let mut entries = e.switcher.usage_entries_by_account(fetch, scheduled)?;
            let now = e.now();
            entries.entry(num.clone()).or_default().next_poll_at = Some(now + 5.0);
            Ok(entries)
        })));
    for jitter in [0.0, 0.5, 0.999] {
        h.engine.hooks.set_jitter(Some(jitter));
        let delay = h.engine.next_delay(TickOutcome::NoAction);
        assert!(delay <= 15.0 * 1.1, "a 15s interval slept {delay:.1}s");
    }
}

#[test]
fn recovery_reads_the_binding_windows_reset() {
    let h = EngineHarness::standard();
    let now = h.now();
    let usage = json!({
        "five_hour": {"pct": 40.0, "resets_at": at(&h, 3600.0)},
        "seven_day": {"pct": 95.0},
    });
    assert_eq!(
        binding_recovery_ts(Some(&usage), &[], now, None, None, None),
        f64::INFINITY
    );
}

#[test]
fn at_limit_still_ranks_by_headroom_when_all_are_above() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct_at(100.0, &at(&h, 60.0))),
        ("2", U::pct_at(91.0, &at(&h, 86400.0))),
        ("3", U::pct_at(97.0, &at(&h, 120.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(first_trigger(&h), "at-limit");
}

// ---------------------------------------------------------------------------
// TestFreshenRoutesThroughGate
//
// Python patches `consume_backup_grant`'s return; here the gate runs for
// real and the refresh POST it makes answers with the kind (the gate passes a
// POST's failure through unchanged).

fn freshen_with_post_error(kind: &str) -> &'static str {
    let h = EngineHarness::new();
    h.seed_expiring(2, "b@example.com", 1);
    let kind = kind.to_owned();
    h.sw.hooks
        .set_refresh(Arc::new(move |_| RefreshOutcome::failed(&kind)));
    h.engine.freshen_target("2", "b@example.com").unwrap()
}

#[test]
fn lock_contention_is_not_reported_as_network_trouble() {
    assert_eq!(freshen_with_post_error("consume-busy"), "consume-busy");
}

#[test]
fn a_candidate_holding_the_live_grant_is_passed_over() {
    assert_eq!(freshen_with_post_error("live-login"), "skip-live-login");
}

#[test]
fn invalid_client_is_not_reported_as_network_trouble() {
    assert_eq!(freshen_with_post_error("invalid_client"), "invalid_client");
}

#[test]
fn unreadable_stash_is_not_reported_as_network_trouble() {
    assert_eq!(
        freshen_with_post_error("stash-unreadable"),
        "stash-unreadable"
    );
}

#[test]
fn store_unmirrored_keeps_its_own_kind() {
    assert_eq!(
        freshen_with_post_error("store-unmirrored"),
        "store-unmirrored"
    );
}

#[test]
fn an_actionable_cause_is_not_hidden_by_a_self_clearing_one() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", 1);
    h.seed_expiring(3, "c@example.com", 1);
    h.make_live("a@example.com", 1);
    h.engine.hooks.set_freshen(Some(Arc::new(|num, _| {
        if num == "2" {
            "store-unmirrored"
        } else {
            "consume-busy"
        }
    })));
    h.tick_with_usage(&[
        ("1", U::val(usage7(95.0, 95.0, Some(R_LATER)))),
        ("2", U::val(usage7(10.0, 10.0, Some(R_SOON)))),
        ("3", U::val(usage7(10.0, 10.0, Some(R_LATEST)))),
    ]);
    let messages: Vec<String> = h
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Error { message, .. } | EventKind::ConfigWarning { message } => {
                Some(message)
            }
            _ => None,
        })
        .collect();
    let msg = messages
        .last()
        .unwrap_or_else(|| panic!("no error event; got {:?}", h.kinds()));
    assert!(
        msg.contains("CLAUDE_SECURESTORAGE_CONFIG_DIR"),
        "got {msg:?}"
    );
}

#[test]
fn a_real_transient_still_reads_transient() {
    assert_eq!(freshen_with_post_error("transient"), "transient");
}

#[test]
fn freshen_calls_consume_gate() {
    let h = EngineHarness::new();
    h.seed_expiring(2, "b@example.com", 1);
    let fresh = crate::pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "sk-y", "refreshToken": "rt-y", "expiresAt": 9_999_999_999_000_i64,
    }}));
    let posted = Arc::new(Mutex::new(Vec::new()));
    let seen = posted.clone();
    h.sw.hooks.set_refresh(Arc::new(move |creds| {
        seen.lock().unwrap().push(creds.to_owned());
        RefreshOutcome {
            credentials: Some(fresh.clone()),
            ..Default::default()
        }
    }));
    assert_eq!(h.engine.freshen_target("2", "b@example.com").unwrap(), "ok");
    let posted = posted.lock().unwrap();
    assert_eq!(posted.len(), 1);
    assert!(
        posted[0].contains("rt-2"),
        "the gate POSTs the slot's grant"
    );
    // The gate persisted the successor.
    assert!(
        h.sw.read_account_credentials("2", "b@example.com")
            .contains("rt-y")
    );
}

// ---------------------------------------------------------------------------
// TestWeeklyThreshold

const EMAILS: [&str; 4] = ["", "a@example.com", "b@example.com", "c@example.com"];

fn weekly(accounts: &[i64], edit: impl FnOnce(&mut AutoSwitchSettings)) -> EngineHarness {
    let h = EngineHarness::with(|s| {
        s.threshold = 85.0;
        s.weekly_threshold = Some(97.0);
        s.hysteresis_pct = 10.0;
        edit(s);
    });
    for n in accounts {
        h.seed(*n, EMAILS[*n as usize]);
    }
    h.make_live(EMAILS[accounts[0] as usize], accounts[0]);
    h
}

fn weekly2() -> EngineHarness {
    weekly(&[1, 2], |_| {})
}

#[test]
fn s1_a_weekly_window_under_its_own_line_holds() {
    let h = weekly2();
    let outcome = h.tick_with_usage(&[("1", u7(5.0, 93.0)), ("2", u7(95.0, 47.0))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.reasons(), vec!["below-threshold"]);
    assert_eq!(details(&h), vec!["7d 93% < 97%"]);
    let poll = first_poll(&h);
    let payload = poll.to_json();
    assert_eq!(payload["windowsPct"]["1"], json!({"5h": 5.0, "7d": 93.0}));
    assert_eq!(payload["headroomPct"]["1"], json!(7.0));
    assert_eq!(payload["threshold"], json!(85.0));
    assert_eq!(payload["weeklyThreshold"], json!(97.0));
    let human = poll.human();
    assert!(
        human.contains("Account-1 (a@example.com): 7d 93% used (switch at 97%)"),
        "{human}"
    );
    assert!(human.contains("#2: 5h 95% · 7d 47%"), "{human}");
}

#[test]
fn poll_event_omits_the_weekly_line_when_unset() {
    let h = weekly(&[1, 2], |s| s.weekly_threshold = None);
    h.tick_with_usage(&[("1", u7(42.0, 10.0)), ("2", u7(5.0, 5.0))]);
    let poll = first_poll(&h);
    assert!(poll.to_json().get("weeklyThreshold").is_none());
    assert!(poll.human().contains("5h 42% used (switch at 85%)"));
}

#[test]
fn poll_event_human_names_the_binding_window_and_its_line() {
    let poll = |headroom: f64, threshold: f64, windows: &[(&str, f64)], weekly: Option<f64>| {
        let mut w = BTreeMap::new();
        if !windows.is_empty() {
            w.insert(
                "1".to_owned(),
                windows.iter().map(|(l, p)| ((*l).to_owned(), *p)).collect(),
            );
        }
        AutoSwitchEvent {
            ts: "2026-01-01T00:00:00Z".into(),
            kind: EventKind::Poll {
                active: Some(json!({"number": 1, "email": "a@example.com"})),
                headroom: [("1".to_owned(), Some(headroom))].into_iter().collect(),
                threshold,
                fetch_errors: BTreeMap::new(),
                windows: w,
                weekly_threshold: weekly,
            },
        }
        .human()
    };
    assert!(
        poll(7.0, 85.0, &[("5h", 5.0), ("7d", 93.0)], Some(97.0))
            .contains("7d 93% used (switch at 97%)")
    );
    assert!(poll(7.0, 85.0, &[], Some(97.0)).contains("93% used (switch at 85%)"));
    assert!(
        poll(58.0, 90.0, &[("5h", 42.0), ("7d", 10.0)], None)
            .contains("5h 42% used (switch at 90%)")
    );
}

#[test]
fn s2_a_weekly_bound_candidate_is_taken_over_a_5h_bound_active() {
    let h = weekly2();
    let outcome = h.tick_with_usage(&[("1", u7(95.0, 47.0)), ("2", u7(5.0, 93.0))]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(first_trigger(&h), "proactive");
}

#[test]
fn s2_control_the_same_fleet_parks_without_a_weekly_line() {
    let h = weekly(&[1, 2], |s| s.weekly_threshold = None);
    let outcome = h.tick_with_usage(&[("1", u7(95.0, 47.0)), ("2", u7(5.0, 93.0))]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.reasons(), vec!["no-qualifying-candidate"]);
}

#[test]
fn an_active_over_its_weekly_line_still_clears_hysteresis() {
    let h = weekly2();
    let outcome = h.tick_with_usage(&[("1", u7(5.0, 98.0)), ("2", u7(80.0, 47.0))]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn the_binding_flip_is_continuous() {
    for pct5 in [86.7, 86.8] {
        let h = weekly2();
        let outcome = h.tick_with_usage(&[("1", u7(pct5, 99.0)), ("2", u7(80.0, 10.0))]);
        assert_eq!(outcome, TickOutcome::Switched, "pct5 {pct5}");
    }
}

#[test]
fn the_exact_boundary_at_the_weekly_line() {
    let h = weekly(&[1, 2], |s| {
        s.threshold = 92.0;
        s.weekly_threshold = Some(86.0);
    });
    let outcome = h.tick_with_usage(&[("1", u7(0.0, 86.0)), ("2", u7(82.0, 0.0))]);
    assert_eq!(outcome, TickOutcome::Switched);
}

#[test]
fn s3_the_weekly_window_binds_exactly_at_its_line() {
    for (pct7, expected) in [(96.9, TickOutcome::NoAction), (97.0, TickOutcome::Switched)] {
        let h = weekly2();
        assert_eq!(
            h.tick_with_usage(&[("1", u7(5.0, pct7)), ("2", u7(5.0, 5.0))]),
            expected,
            "pct7 {pct7}"
        );
    }
}

#[test]
fn s3_a_candidate_at_its_weekly_line_is_not_landable() {
    for (pct7, expected) in [(97.0, TickOutcome::Blocked), (96.9, TickOutcome::Switched)] {
        let h = weekly2();
        assert_eq!(
            h.tick_with_usage(&[("1", u7(95.0, 10.0)), ("2", u7(5.0, pct7))]),
            expected,
            "pct7 {pct7}"
        );
    }
}

#[test]
fn s4_with_weekly_unset_the_trigger_flips_where_the_scalar_did() {
    for base in [90.0, 95.0] {
        for window in ["5h", "7d"] {
            for (offset, expected) in [(-0.1, TickOutcome::NoAction), (0.0, TickOutcome::Switched)]
            {
                let h = weekly(&[1, 2], |s| {
                    s.threshold = base;
                    s.weekly_threshold = None;
                });
                let pct = base + offset;
                let active = if window == "5h" {
                    u7(pct, 0.0)
                } else {
                    u7(0.0, pct)
                };
                assert_eq!(
                    h.tick_with_usage(&[("1", active), ("2", u7(0.0, 0.0))]),
                    expected,
                    "base {base} window {window} offset {offset}"
                );
            }
        }
    }
}

/// `_fetch_sets`: the `fetch` sets one collection asks for.
fn fetch_sets(
    h: &EngineHarness,
    active: Value,
    threshold: Option<f64>,
    weekly: Option<f64>,
) -> Vec<BTreeSet<String>> {
    let now = h.now();
    let entries: BTreeMap<_, _> = ["1", "2", "3"]
        .iter()
        .map(|n| {
            let v = if *n == "1" {
                active.clone()
            } else {
                usage7(10.0, 10.0, None)
            };
            ((*n).to_owned(), entry_for(&U::val(v), now))
        })
        .collect();
    let calls = h.serve_entries(entries);
    let rt = h.engine.runtime().clone();
    h.engine
        .collect_scheduled_usage(&rt, "1", &BTreeSet::new(), threshold, weekly)
        .unwrap();
    h.engine.hooks.set_entries(None);
    let calls = calls.lock().unwrap();
    calls
        .iter()
        .map(|f| f.clone().unwrap_or_default())
        .collect()
}

#[test]
fn s5_escalation_is_measured_against_each_windows_own_line() {
    let h = weekly(&[1, 2, 3], |_| {});
    let full: BTreeSet<String> = ["1", "2", "3"].iter().map(|s| s.to_string()).collect();
    assert!(fetch_sets(&h, usage7(20.0, 83.0, None), Some(85.0), Some(97.0)).contains(&full));
    assert!(!fetch_sets(&h, usage7(20.0, 81.0, None), Some(85.0), Some(97.0)).contains(&full));
    assert!(fetch_sets(&h, usage7(20.0, 81.0, None), Some(85.0), None).contains(&full));
    assert!(!fetch_sets(&h, usage7(20.0, 81.0, None), None, None).contains(&full));
}

#[test]
fn the_phase2_refetch_reads_fresh_windows() {
    let h = weekly(&[1, 2, 3], |s| s.strategy = "consume-first".into());
    let stored: BTreeMap<String, Value> = [
        ("1", usage7(5.0, 50.0, Some(R_LATER))),
        ("2", usage7(5.0, 80.0, Some(R_SOON))),
        ("3", usage7(5.0, 50.0, Some(R_LATEST))),
    ]
    .into_iter()
    .map(|(n, v)| (n.to_owned(), v))
    .collect();
    let mut fresh = stored.clone();
    fresh.insert("2".into(), usage7(5.0, 97.0, Some(R_SOON)));
    let all: BTreeSet<String> = ["1", "2", "3"].iter().map(|s| s.to_string()).collect();
    let sets = Arc::new(Mutex::new(Vec::new()));
    let seen = sets.clone();
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |e, fetch, _| {
            let requested = fetch.cloned().unwrap_or_default();
            let view = if requested == all { &fresh } else { &stored };
            seen.lock().unwrap().push(requested);
            let now = e.now();
            Ok(view
                .iter()
                .map(|(n, v)| (n.clone(), entry_for(&U::val(v.clone()), now)))
                .collect())
        })));
    let outcome = h.engine.tick();
    assert_eq!(outcome, TickOutcome::NoAction, "{:?}", h.events());
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["already-consuming-soonest"]);
    let full: BTreeSet<String> = ["1", "2", "3"].iter().map(|s| s.to_string()).collect();
    assert_eq!(
        sets.lock().unwrap().iter().filter(|s| **s == full).count(),
        1
    );
}

#[test]
fn s6_exhaustion_is_physical() {
    let h = weekly2();
    let reset = iso_at(h.now() + 3600.0);
    let outcome = h.tick_with_usage(&[
        ("1", U::val(usage7(5.0, 100.0, Some(&reset)))),
        ("2", u7(5.0, 5.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(first_trigger(&h), "at-limit");
}

#[test]
fn s6_an_exhausted_weekly_window_is_never_a_target() {
    let h = weekly(&[1, 2, 3], |_| {});
    let far = iso_at(h.now() + 5.0 * 86400.0);
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 10.0)),
        ("2", U::val(usage7(5.0, 100.0, Some(&far)))),
        ("3", u7(5.0, 50.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn s6_the_all_exhausted_sleep_is_unchanged() {
    let h = weekly2();
    let (r1, r2) = (h.now() + 7200.0, h.now() + 3600.0);
    let outcome = h.tick_with_usage(&[
        ("1", U::val(usage7(5.0, 100.0, Some(&iso_at(r1))))),
        ("2", U::val(usage7(5.0, 100.0, Some(&iso_at(r2))))),
    ]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert!(h.kinds().contains(&"all-exhausted"));
    let until = h.engine.runtime().sleep_until_ts.unwrap();
    assert!(
        (until - (r2 + crate::poll_policy::RESET_SLACK_S)).abs() < 1e-6,
        "{until}"
    );
}

#[test]
fn s7_the_lines_come_from_the_settings_object_not_the_file() {
    let h = weekly2();
    crate::settings::set_setting(&h.base.env, &h.sw.backup_dir, "autoswitch.threshold", "90")
        .unwrap();
    crate::settings::set_setting(
        &h.base.env,
        &h.sw.backup_dir,
        "autoswitch.weeklyThreshold",
        "50",
    )
    .unwrap();
    let outcome = h.tick_with_usage(&[("1", u7(5.0, 93.0)), ("2", u7(95.0, 47.0))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(details(&h), vec!["7d 93% < 97%"]);
    assert_eq!(
        h.sw.poll_policy_inputs(),
        PollInputs {
            threshold: 85.0,
            weekly_threshold: Some(97.0),
            models: vec![],
        }
    );
}

#[test]
fn a_weekly_line_below_the_5h_line_is_honoured() {
    for (active, expected, detail) in [
        (u7(10.0, 85.0), TickOutcome::Switched, None),
        (u7(85.0, 10.0), TickOutcome::NoAction, Some("5h 85% < 90%")),
    ] {
        let h = weekly(&[1, 2], |s| {
            s.threshold = 90.0;
            s.weekly_threshold = Some(80.0);
        });
        assert_eq!(
            h.tick_with_usage(&[("1", active), ("2", u7(5.0, 5.0))]),
            expected
        );
        if let Some(detail) = detail {
            assert_eq!(details(&h), vec![detail]);
        }
    }
}

#[test]
fn a_scoped_window_uses_the_weekly_line() {
    for (fable, weekly_line, expected, detail) in [
        (
            90.0,
            Some(97.0),
            TickOutcome::NoAction,
            Some("Fable 90% < 97%"),
        ),
        (97.0, Some(97.0), TickOutcome::Switched, None),
        (90.0, None, TickOutcome::Switched, None),
    ] {
        let h = weekly(&[1, 2], |s| {
            s.weekly_threshold = weekly_line;
            s.model = Some("Fable".into());
        });
        let outcome = h.tick_with_usage(&[
            ("1", U::val(model_usage(5.0, fable))),
            ("2", U::val(model_usage(5.0, 5.0))),
        ]);
        assert_eq!(outcome, expected, "fable {fable} weekly {weekly_line:?}");
        if let Some(detail) = detail {
            assert_eq!(details(&h), vec![detail]);
        }
    }
}

#[test]
fn hysteresis_is_measured_in_policy_headroom() {
    for (pct7, expected) in [(93.0, TickOutcome::Blocked), (90.0, TickOutcome::Switched)] {
        let h = weekly2();
        assert_eq!(
            h.tick_with_usage(&[("1", u7(90.0, 10.0)), ("2", u7(5.0, pct7))]),
            expected,
            "pct7 {pct7}"
        );
    }
}

#[test]
fn ranking_sorts_by_policy_headroom() {
    let h = weekly(&[1, 2, 3], |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 10.0)),
        ("2", u7(75.0, 10.0)),
        ("3", u7(5.0, 80.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn the_census_reads_each_windows_own_line() {
    let h = weekly(&[1, 2, 3], |_| {});
    let outcome = h.tick_with_usage(&[
        ("1", u7(92.0, 10.0)),
        ("2", U::val(usage7(5.0, 93.0, Some(R_LATEST)))),
        ("3", U::val(usage7(5.0, 98.0, Some(R_SOON)))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn the_consume_first_hold_names_the_window() {
    let h = weekly(&[1], |s| s.strategy = "consume-first".into());
    assert_eq!(
        h.tick_with_usage(&[("1", u7(5.0, 93.0))]),
        TickOutcome::NoAction
    );
    assert_eq!(h.reasons(), vec!["below-threshold"]);
    assert_eq!(details(&h), vec!["7d 93% < 97%"]);
}

#[test]
fn the_no_return_release_reads_the_barred_accounts_own_lines() {
    let h = weekly2();
    let state = state_of(json!({"lastSwitchFrom": "2"}));
    let usage = usage_map(&[("2", Some(usage7(5.0, 93.0, None)))]);
    let headroom = headroom_map(&[("2", Some(7.0))]);
    let released = h.engine.no_return_account(
        "proactive",
        &state,
        &headroom,
        None,
        true,
        &h.settings,
        None,
        &usage,
        None,
    );
    assert_eq!(released, None);
    let one_line = AutoSwitchSettings {
        threshold: 85.0,
        ..Default::default()
    };
    let held = h.engine.no_return_account(
        "proactive",
        &state,
        &headroom,
        None,
        true,
        &one_line,
        None,
        &usage,
        None,
    );
    assert_eq!(held.as_deref(), Some("2"));
}

#[test]
fn the_failover_landing_leg_reads_the_peers_own_lines() {
    let h = EngineHarness::new();
    let state = state_of(json!({
        "lastSwitchFrom": "1",
        "leftHeadroom": null,
        "leftRecoveryAt": null,
        "leftTrigger": "failover",
    }));
    let usage = usage_map(&[
        ("1", Some(usage7(5.0, 93.0, None))),
        ("2", Some(usage7(95.0, 10.0, None))),
    ]);
    let headroom = headroom_map(&[("1", Some(7.0))]);
    let with_weekly = AutoSwitchSettings {
        threshold: 85.0,
        weekly_threshold: Some(97.0),
        ..Default::default()
    };
    let one_line = AutoSwitchSettings {
        threshold: 85.0,
        ..Default::default()
    };
    let call = |s: &AutoSwitchSettings| {
        h.engine.left_account_recovered(
            &state,
            &usage,
            &headroom,
            Some(5.0),
            s,
            T0,
            Some("2"),
            None,
            None,
        )
    };
    assert!(call(&with_weekly));
    assert!(!call(&one_line));
}

fn bound_usage(now: f64) -> Value {
    json!({
        "five_hour": {"pct": 90.0, "resets_at": iso_at(now + 3600.0)},
        "seven_day": {"pct": 93.0, "resets_at": iso_at(now + 100.0 * 3600.0)},
    })
}

#[test]
fn binding_recovery_reads_the_window_with_the_least_policy_headroom() {
    let now = T0;
    let usage = bound_usage(now);
    let got = binding_recovery_ts(Some(&usage), &[], now, Some(85.0), Some(97.0), None);
    assert!((got - (now + 3600.0)).abs() < 1e-6);
    let got = binding_recovery_ts(Some(&usage), &[], now, None, None, None);
    assert!((got - (now + 100.0 * 3600.0)).abs() < 1e-6);
}

#[test]
#[should_panic(expected = "threshold is required")]
fn binding_recovery_needs_a_threshold_beside_a_weekly_line() {
    let usage = bound_usage(T0);
    binding_recovery_ts(Some(&usage), &[], T0, None, Some(97.0), None);
}

#[test]
fn apply_threshold_keeps_the_weekly_pin() {
    let h = weekly2();
    h.engine.apply_threshold(72.0);
    assert_eq!(
        h.sw.poll_policy_inputs(),
        PollInputs {
            threshold: 72.0,
            weekly_threshold: Some(97.0),
            models: vec![],
        }
    );
    assert_eq!(h.engine.settings().weekly_threshold, Some(97.0));
}

// ---------------------------------------------------------------------------
// TestHeaderProbeReadings

#[test]
fn partial_reading_is_not_a_target() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        (
            "2",
            U::val(header_usage(json!({"five_hour": {"pct": 5.0}}))),
        ),
        ("3", U::pct(40.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn complete_reading_is_a_target() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        (
            "2",
            U::val(header_usage(
                json!({"five_hour": {"pct": 5.0}, "seven_day": {"pct": 5.0}}),
            )),
        ),
        ("3", U::pct(40.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn weekly_only_active_reading_does_not_fail_over() {
    let h = EngineHarness::standard();
    for _ in 0..3 {
        let outcome = h.tick_with_usage(&[
            (
                "1",
                U::val(header_usage(json!({"seven_day": {"pct": 50.0}}))),
            ),
            ("2", U::pct(10.0)),
            ("3", U::pct(10.0)),
        ]);
        assert_eq!(outcome, TickOutcome::NoAction);
    }
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["below-threshold"; 3]);
}

#[test]
fn weekly_only_reading_is_a_target() {
    let h = EngineHarness::standard();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        (
            "2",
            U::val(header_usage(json!({"seven_day": {"pct": 0.0}}))),
        ),
        ("3", U::pct(40.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn rejected_probe_is_not_a_target() {
    let h = EngineHarness::standard();
    let rejected = json!({
        "five_hour": {"pct": 5.0},
        "seven_day": {"pct": 5.0},
        "rejected": {"retry_after_s": 600.0, "resets_at": iso_at(h.now() + 600.0)},
    });
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::val(header_usage(rejected))),
        ("3", U::pct(40.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn fable_switching_needs_the_fable_bucket() {
    let h = EngineHarness::standard_with(|s| s.model = Some("Fable".into()));
    let outcome = h.tick_with_usage(&[
        ("1", U::val(model_usage(5.0, 100.0))),
        (
            "2",
            U::val(header_usage(
                json!({"five_hour": {"pct": 5.0}, "seven_day": {"pct": 0.0}}),
            )),
        ),
        ("3", U::val(model_usage(5.0, 60.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}
