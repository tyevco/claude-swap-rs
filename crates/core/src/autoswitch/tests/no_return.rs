//! `TestAllAboveHeadroomDoesNotFlap` (tests/test_autoswitch.py): over the
//! threshold the headroom ranking needs its own anti-flap margin, and the
//! no-return bar keeps a capped move one-way without locking the engine out.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::autoswitch::rank::RankArgs;
use crate::autoswitch::testkit::{EngineHarness, T0, U, entry_for, iso_at, usage};
use crate::autoswitch::{
    AutoSwitchEngine, EventKind, Headroom, Reading, SPENT_HEADROOM_PCT, State, TickOutcome, Usage,
};
use crate::clock::Clock;
use crate::settings::AutoSwitchSettings;

/// `_at(harness, seconds)`: `now + seconds` as an ISO reset.
fn at(h: &EngineHarness, secs: f64) -> String {
    iso_at(h.now() + secs)
}

/// `_days_out(harness, hours)`: an absolute reset anchored on first use, so
/// it draws nearer as the clock advances.
#[derive(Default)]
struct Anchors(RefCell<HashMap<String, String>>);

impl Anchors {
    fn get(&self, h: &EngineHarness, hours: f64) -> String {
        self.0
            .borrow_mut()
            .entry(format!("{hours}"))
            .or_insert_with(|| at(h, hours * 3600.0))
            .clone()
    }
}

fn ua(pct: f64, reset: &str) -> U {
    U::pct_at(pct, reset)
}

/// `_usage7(pct5, pct7, reset7)`.
fn u7(pct5: f64, pct7: f64, reset7: Option<&str>) -> U {
    let mut seven = json!({"pct": pct7});
    if let Some(r) = reset7 {
        seven["resets_at"] = json!(r);
    }
    U::val(json!({"five_hour": {"pct": pct5}, "seven_day": seven}))
}

fn harness_n(n: i64) -> EngineHarness {
    harness_n_with(n, |_| {})
}

fn harness_n_with(n: i64, edit: impl FnOnce(&mut AutoSwitchSettings)) -> EngineHarness {
    let h = EngineHarness::with(edit);
    let emails = ["a@example.com", "b@example.com", "c@example.com"];
    for num in 1..=n {
        h.seed(num, emails[(num - 1) as usize]);
    }
    h.make_live("a@example.com", 1);
    h
}

fn state(v: Value) -> State {
    v.as_object().unwrap().clone()
}

fn headroom(pairs: &[(&str, Option<f64>)]) -> Headroom {
    pairs.iter().map(|(n, h)| ((*n).to_owned(), *h)).collect()
}

/// `{n: _usage(100 - h)}` for the readable rows.
fn usage_from(h: &Headroom) -> Usage {
    h.iter()
        .filter_map(|(n, v)| v.map(|v| (n.clone(), Reading::Usage(usage(100.0 - v, None)))))
        .collect()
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

fn mutate(h: &EngineHarness, f: impl FnOnce(&mut State)) {
    h.engine.mutate_state(f).unwrap();
}

fn current(h: &EngineHarness) -> Option<String> {
    h.sw.current_account_number().unwrap()
}

/// Three unreadable-active ticks: a real failover from 1 onto 2.
fn failover_onto_two(h: &EngineHarness, peer_reset: &str) {
    let mut outcome = None;
    for _ in 0..3 {
        outcome = Some(h.tick_with_usage(&[("1", U::None), ("2", ua(4.0, peer_reset))]));
        h.advance(60.0);
    }
    assert_eq!(outcome, Some(TickOutcome::Switched), "{:?}", h.events());
    assert_eq!(h.active_number(), Some(2));
}

fn assert_failover_snapshot(h: &EngineHarness) {
    let state = h.state();
    assert!(
        state.contains_key("leftHeadroom"),
        "premise: keys written on failover"
    );
    assert!(state["leftHeadroom"].is_null());
    assert!(state["leftRecoveryAt"].is_null());
}

#[test]
fn one_point_of_headroom_does_not_move() {
    // The measured flap: 95% active against a 94% peer, both days out.
    let h = EngineHarness::standard();
    let d = Anchors::default();
    let outcome = h.tick_with_usage(&[
        ("1", ua(95.0, &d.get(&h, 109.0))),
        ("2", ua(94.0, &d.get(&h, 80.0))),
        ("3", ua(99.0, &d.get(&h, 50.0))),
    ]);
    assert_eq!(
        h.active_number(),
        Some(1),
        "moved for one point of headroom"
    );
    assert_ne!(outcome, TickOutcome::Switched);
}

#[test]
fn the_return_leg_is_blocked_too() {
    let h = EngineHarness::standard();
    let d = Anchors::default();
    let outcome = h.tick_with_usage(&[
        ("1", ua(96.0, &d.get(&h, 109.0))),
        ("2", ua(95.0, &d.get(&h, 80.0))),
        ("3", ua(99.0, &d.get(&h, 50.0))),
    ]);
    assert_eq!(h.active_number(), Some(1));
    assert_ne!(outcome, TickOutcome::Switched);
}

#[test]
fn nine_points_beat_a_spent_peer_back_in_an_hour() {
    // Acct 2 works again in an hour but hits its limit within minutes of
    // landing; acct 3's nine points carry the session through that hour.
    let h = EngineHarness::standard();
    let d = Anchors::default();
    let outcome = h.tick_with_usage(&[
        ("1", ua(99.0, &d.get(&h, 300.0))),
        ("2", ua(98.5, &d.get(&h, 1.0))),
        ("3", ua(91.0, &d.get(&h, 400.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

fn moves(seen: &[i64]) -> Vec<i64> {
    seen.iter()
        .enumerate()
        .filter(|(i, n)| *i == 0 || **n != seen[i - 1])
        .map(|(_, n)| *n)
        .collect()
}

#[test]
fn a_burn_walk_settles_instead_of_oscillating() {
    // Only the active burns, both resets days out: a walk must settle, at
    // most two moves in 24 ticks, then stationary.
    let h = EngineHarness::standard();
    let d = Anchors::default();
    let mut pct: BTreeMap<i64, f64> = [(1, 96.0), (2, 92.0)].into();
    let mut seen = Vec::new();
    for _ in 0..24 {
        h.tick_with_usage(&[
            ("1", ua(pct[&1], &d.get(&h, 20.0))),
            ("2", ua(pct[&2], &d.get(&h, 80.0))),
        ]);
        let active = h.active_number().unwrap();
        seen.push(active);
        let p = pct.get_mut(&active).unwrap();
        *p = (*p + 0.25).min(99.95);
        h.advance(301.0);
    }
    assert!(moves(&seen).len() <= 2, "move sequence {:?}", moves(&seen));
    let last = *seen.last().unwrap();
    assert_eq!(
        seen[seen.len() - 4..],
        [last; 4],
        "trace {seen:?} never settled"
    );
}

#[test]
fn the_no_return_filter_does_not_block_the_at_limit_escape() {
    // at-limit and failover skip every anti-flap gate: we escape a dead
    // account, the peer we left may be the only place to go.
    let h = EngineHarness::standard();
    mutate(&h, |st| {
        st.insert("lastSwitchFrom".into(), json!("2"));
    });
    let outcome = h.tick_with_usage(&[("1", U::pct(100.0)), ("2", U::pct(0.0))]);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.events());
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn a_burn_walk_never_returns_to_what_it_left() {
    // A walk on a pair that starts level ends, however it moves: the
    // property is SETTLING, not a move count.
    let h = EngineHarness::standard();
    let d = Anchors::default();
    let mut pct: BTreeMap<i64, f64> = [(1, 92.0), (2, 92.0)].into();
    let mut seen = Vec::new();
    for _ in 0..60 {
        h.tick_with_usage(&[
            ("1", ua(pct[&1], &d.get(&h, 500.0))),
            ("2", ua(pct[&2], &d.get(&h, 400.0))),
        ]);
        let active = h.active_number().unwrap();
        seen.push(active);
        let p = pct.get_mut(&active).unwrap();
        *p = (*p + 0.5).min(99.95);
        h.advance(301.0);
    }
    let tail: std::collections::BTreeSet<_> = seen[seen.len() - 8..].iter().collect();
    assert_eq!(
        tail.len(),
        1,
        "move sequence {:?} never settled",
        moves(&seen)
    );
}

#[test]
fn a_proactive_move_does_not_lock_out_the_next_one() {
    // One ordinary proactive move must not disable proactive switching: the
    // peer resets to full while the new active burns.
    let h = EngineHarness::standard();
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(92.0, &d.get(&h, 500.0))),
            ("2", ua(10.0, &d.get(&h, 400.0))),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for _ in 0..20 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(0.0, &d.get(&h, 400.0))),
            ("2", ua(97.0, &d.get(&h, 500.0))),
        ]));
        h.advance(1801.0);
    }
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn an_ordinary_departure_does_not_stall_on_a_weekly_bound_peer() {
    // A weekly-bound peer never improves on its own baseline, so only the
    // relational dominance leg (`70 > active x 2 + 3`) can release it; an
    // absolute floor <= 70 would fire on the first tick.
    let h = harness_n_with(2, |s| s.strategy = "consume-first".into());
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", u7(30.0, 30.0, Some(&d.get(&h, 20.0)))),
            ("2", u7(50.0, 50.0, Some(&d.get(&h, 10.0)))),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for active_pct in [50.0, 80.0, 90.0, 95.0, 98.0, 99.5, 100.0] {
        outcomes.push(h.tick_with_usage(&[
            ("1", u7(30.0, 30.0, Some(&d.get(&h, 20.0)))),
            ("2", u7(active_pct, active_pct, Some(&d.get(&h, 400.0)))),
        ]));
        h.advance(301.0);
    }
    assert_ne!(outcomes[0], TickOutcome::Switched, "{outcomes:?}");
    assert!(
        outcomes[..outcomes.len() - 1].contains(&TickOutcome::Switched),
        "{outcomes:?}"
    );
}

fn all_exhausted(h: &EngineHarness) -> bool {
    h.events()
        .iter()
        .any(|e| matches!(e.kind, EventKind::AllExhausted { .. }))
}

#[test]
fn a_filtered_candidate_does_not_forge_an_all_exhausted_claim() {
    // A barred peer at 0% must still disprove "every account is exhausted".
    let h = harness_n(3);
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(92.0, &d.get(&h, 500.0))),
            ("2", ua(10.0, &d.get(&h, 400.0))),
            ("3", ua(100.0, &d.get(&h, 300.0))),
        ]),
        TickOutcome::Switched
    );
    h.advance(301.0);
    h.clear_events();
    h.tick_with_usage(&[
        ("1", ua(0.0, &d.get(&h, 400.0))),
        ("2", ua(97.0, &d.get(&h, 500.0))),
        ("3", ua(100.0, &d.get(&h, 300.0))),
    ]);
    assert!(!all_exhausted(&h), "{:?}", h.kinds());
}

#[test]
fn the_bar_does_not_hide_the_account_from_the_census() {
    // Drives the barred branch: 15 pts against an active on 10 does not
    // release, and the barred account must still count as not exhausted.
    let h = harness_n(3);
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(92.0, &d.get(&h, 500.0))),
            ("2", ua(10.0, &d.get(&h, 400.0))),
            ("3", ua(100.0, &d.get(&h, 300.0))),
        ]),
        TickOutcome::Switched
    );
    h.advance(301.0);
    h.clear_events();
    h.tick_with_usage(&[
        ("1", ua(85.0, &d.get(&h, 400.0))),
        ("2", ua(90.0, &d.get(&h, 500.0))),
        ("3", ua(100.0, &d.get(&h, 300.0))),
    ]);
    assert!(!all_exhausted(&h), "{:?}", h.kinds());
}

#[test]
fn the_bar_lifts_when_it_would_leave_nothing() {
    // A bar that leaves the engine nothing to choose is a stall: the barred
    // peer recovered (full, resets soonest), so consume-first must return.
    let h = harness_n_with(2, |s| s.strategy = "consume-first".into());
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", u7(95.0, 95.0, Some(&d.get(&h, 500.0)))),
            ("2", u7(5.0, 5.0, Some(&d.get(&h, 400.0)))),
        ]),
        TickOutcome::Switched
    );
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for _ in 0..20 {
        outcomes.push(h.tick_with_usage(&[
            ("1", u7(0.0, 0.0, Some(&d.get(&h, 10.0)))),
            ("2", u7(30.0, 30.0, Some(&d.get(&h, 500.0)))),
        ]));
        h.advance(1801.0);
    }
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn the_bar_never_applies_to_an_escape() {
    // 12 pts against an active on 10 does not clear the capped margin (13),
    // so only the trigger check can answer.
    let h = EngineHarness::standard();
    let st = state(json!({"lastSwitchFrom": 1}));
    let hr = headroom(&[("1", Some(12.0)), ("2", Some(10.0)), ("3", Some(1.0))]);
    let us = usage_from(&hr);
    for trigger in ["at-limit", "failover"] {
        for active in [Some(10.0), None] {
            assert_eq!(
                h.engine.no_return_account(
                    trigger,
                    &st,
                    &hr,
                    active,
                    true,
                    &h.settings,
                    None,
                    &us,
                    None
                ),
                None,
                "trigger={trigger} active={active:?} barred the account we left"
            );
        }
    }
    assert_eq!(
        h.engine
            .no_return_account(
                "proactive",
                &st,
                &hr,
                Some(10.0),
                true,
                &h.settings,
                None,
                &us,
                None
            )
            .as_deref(),
        Some("1"),
        "premise: these inputs are barred when the trigger allows it"
    );
}

/// `test_the_bar_only_holds_while_the_engine_is_where_it_landed`: the bar
/// refuses to undo THIS ENGINE's own last move; a hand switch away already
/// undid it. A missing `lastSwitchTo` keeps the bar, and an integer one
/// compares equal to the string `current`.
fn bar_only_holds_while_landed(landed: Option<Value>, live: i64, expect: &str) {
    let h = harness_n_with(3, |s| s.threshold = 80.0);
    // Fixed instants: account 1's reset is the SAME at departure and on the
    // deciding tick, so the recovery leg cannot release.
    let back: BTreeMap<&str, String> = [("1", 1800.0), ("2", 7200.0), ("3", 3600.0)]
        .into_iter()
        .map(|(n, s)| (n, at(&h, s)))
        .collect();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(89.0, &back["1"])),
            ("2", ua(10.0, &back["2"])),
            ("3", ua(89.0, &back["3"])),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    let st = h.state();
    assert_eq!(st["lastSwitchFrom"], json!(1), "premise: an int `from`");
    assert_eq!(st["lastSwitchTo"], json!("2"), "premise: a str `to`");
    mutate(&h, |st| match landed {
        None => {
            st.shift_remove("lastSwitchTo");
        }
        Some(v) => {
            st.insert("lastSwitchTo".into(), v);
        }
    });
    if live != 2 {
        h.make_live("c@example.com", 3); // the user switches BY HAND
    }
    assert_eq!(current(&h), Some(live.to_string()));
    h.advance(301.0);
    h.tick_with_usage(&[
        ("1", ua(88.0, &back["1"])),
        ("2", ua(95.0, &back["2"])),
        ("3", ua(91.5, &back["3"])),
    ]);
    assert_eq!(current(&h).as_deref(), Some(expect), "{:?}", h.events());
}

#[test]
fn bar_holds_while_on_the_landing() {
    bar_only_holds_while_landed(Some(json!("2")), 2, "3");
}

#[test]
fn bar_lifts_after_a_hand_switch() {
    bar_only_holds_while_landed(Some(json!("2")), 3, "1");
}

#[test]
fn bar_holds_while_on_the_landing_recorded_as_int() {
    bar_only_holds_while_landed(Some(json!(2)), 2, "3");
}

#[test]
fn bar_lifts_after_a_hand_switch_recorded_as_int() {
    bar_only_holds_while_landed(Some(json!(2)), 3, "1");
}

#[test]
fn bar_holds_for_a_pre_upgrade_record() {
    bar_only_holds_while_landed(None, 3, "3");
}

#[test]
fn the_bar_actually_removes_the_account_from_the_ranking() {
    let h = EngineHarness::standard();
    let settings = AutoSwitchSettings::default();
    let cands = vec!["1".to_owned(), "3".to_owned()];
    let us = usage_map(&[
        ("1", Some(usage(40.0, None))),
        ("2", Some(usage(96.0, None))),
        ("3", Some(usage(99.0, None))),
    ]);
    let hr = headroom(&[("1", Some(60.0)), ("2", Some(4.0)), ("3", Some(1.0))]);
    let args = RankArgs {
        trigger: "proactive",
        consume_first: false,
        oauth_candidates: &cands,
        no_return: None,
        usage: &us,
        headroom: &hr,
        current: "2",
        active_headroom: Some(4.0),
        settings: &settings,
        now: h.now(),
        thresholds: None,
    };
    let (unbarred, _, _) = h.engine.rank_candidates(&args);
    let (barred, _, _) = h.engine.rank_candidates(&RankArgs {
        no_return: Some("1"),
        ..args
    });
    assert_eq!(
        unbarred,
        vec!["1"],
        "premise: account 1 is the pick unbarred"
    );
    assert!(
        barred.is_empty(),
        "the bar did not remove account 1: {barred:?}"
    );
}

/// One proactive 1->2 move, then 30 hourly ticks with the barred peer
/// recovered (reset 10h out against 500h at departure) on 7.5 pts, the
/// active on 4, and a third account on `third`.
fn bar_lifts_for_unchoosable_alternative(third: f64) {
    let h = harness_n(3);
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(92.0, &d.get(&h, 500.0))),
            ("2", ua(10.0, &d.get(&h, 400.0))),
            ("3", ua(third, &d.get(&h, 300.0))),
        ]),
        TickOutcome::Switched
    );
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for _ in 0..30 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(92.5, &d.get(&h, 10.0))),
            ("2", ua(96.0, &d.get(&h, 500.0))),
            ("3", ua(third, &d.get(&h, 300.0))),
        ]));
        h.advance(3601.0);
    }
    assert!(
        outcomes.contains(&TickOutcome::Switched),
        "{:?}",
        &outcomes[..6]
    );
}

#[test]
fn the_bar_lifts_when_the_only_alternative_cannot_be_chosen() {
    // A third account at its limit exists but offers the ranking nothing.
    bar_lifts_for_unchoosable_alternative(100.0);
}

#[test]
fn the_bar_lifts_for_an_alternative_the_ranking_would_reject() {
    // One point is > 0 but clears no ranking gate.
    bar_lifts_for_unchoosable_alternative(99.0);
}

#[test]
fn an_unreadable_barred_account_does_not_crash_the_tick() {
    // Unknown headroom is not evidence it beats us: the bar stays.
    let h = EngineHarness::standard();
    let st = state(json!({"lastSwitchFrom": 1}));
    let hr = headroom(&[("2", Some(10.0)), ("3", Some(40.0))]);
    let us = usage_from(&hr);
    assert_eq!(
        h.engine
            .no_return_account(
                "proactive",
                &st,
                &hr,
                Some(10.0),
                true,
                &h.settings,
                None,
                &us,
                None
            )
            .as_deref(),
        Some("1")
    );
}

#[test]
fn the_same_fleet_moves_with_the_bar_cleared() {
    // Control for the tests above: identical state, `lastSwitchFrom` popped.
    let h = harness_n(3);
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(92.0, &d.get(&h, 500.0))),
            ("2", ua(10.0, &d.get(&h, 400.0))),
            ("3", ua(99.0, &d.get(&h, 300.0))),
        ]),
        TickOutcome::Switched
    );
    h.advance(301.0);
    mutate(&h, |st| {
        st.shift_remove("lastSwitchFrom");
    });
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(92.5, &d.get(&h, 10.0))),
            ("2", ua(96.0, &d.get(&h, 500.0))),
            ("3", ua(99.0, &d.get(&h, 300.0))),
        ]),
        TickOutcome::Switched
    );
}

#[test]
fn the_bar_reaches_the_ranking_through_tick() {
    // The bar's production wiring: it changes the DESTINATION. Account 1 has
    // not recovered and clears the active's margin, so barred the engine
    // takes 3; unbarred (control) it takes 1.
    let h = harness_n(3);
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(92.0, &d.get(&h, 500.0))),
            ("2", ua(10.0, &d.get(&h, 400.0))),
            ("3", ua(50.0, &d.get(&h, 300.0))),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    h.advance(301.0);
    assert!(!h.state()["lastSwitchFrom"].is_null());
    let second = |h: &EngineHarness| {
        h.tick_with_usage(&[
            ("1", ua(91.0, &d.get(h, 500.0))),
            ("2", ua(96.0, &d.get(h, 400.0))),
            ("3", ua(92.5, &d.get(h, 300.0))),
        ])
    };
    assert_eq!(second(&h), TickOutcome::Switched);
    assert_eq!(
        h.active_number(),
        Some(3),
        "went back to the account it just left"
    );

    h.make_live("b@example.com", 2);
    h.advance(301.0);
    mutate(&h, |st| {
        st.shift_remove("lastSwitchFrom");
    });
    assert_eq!(second(&h), TickOutcome::Switched);
    assert_eq!(
        h.active_number(),
        Some(1),
        "premise: unbarred, account 1 is the pick"
    );
}

/// The shared departure: 1 at 4 pts / 500h, 2 at 8 pts / 400h; then an hour.
fn depart_four_for_eight(h: &EngineHarness, d: &Anchors) {
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(96.0, &d.get(h, 500.0))),
            ("2", ua(92.0, &d.get(h, 400.0))),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    h.advance(3612.0);
}

#[test]
fn the_release_needs_the_barred_account_to_have_improved() {
    // The barred account is exactly as we left it while the active burns
    // past where a bare `h > active x 2` leg opened (1.8 pts) down to 0.5:
    // the ranking flipped because the active burned, not because the target
    // recovered.
    let h = harness_n(2);
    let d = Anchors::default();
    depart_four_for_eight(&h, &d);
    let mut outcomes = Vec::new();
    for active_pct in [98.0, 98.2, 98.4, 99.0, 99.5] {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(96.0, &d.get(&h, 500.0))),
            ("2", ua(active_pct, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    assert!(!outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn the_release_fires_on_this_same_fleet_once_the_peer_actually_improves() {
    let h = harness_n(2);
    let d = Anchors::default();
    depart_four_for_eight(&h, &d);
    let mut outcomes = Vec::new();
    for _ in 0..10 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(0.0, &d.get(&h, 500.0))),
            ("2", ua(98.0, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn the_release_fires_when_the_barred_account_recovered() {
    // Same as above: the barred account reset to full must move the engine.
    let h = harness_n(2);
    let d = Anchors::default();
    depart_four_for_eight(&h, &d);
    let mut outcomes = Vec::new();
    for _ in 0..10 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(0.0, &d.get(&h, 500.0))),
            ("2", ua(98.0, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn a_departure_at_full_quota_is_immediately_eligible() {
    // `h >= left + 3` is unsatisfiable at a 100-point departure; the clamp
    // to 100 keeps it reachable.
    let h = harness_n_with(2, |s| {
        s.strategy = "consume-first".into();
        s.threshold = 90.0;
    });
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", u7(0.0, 0.0, Some(&d.get(&h, 500.0)))),
            ("2", u7(0.0, 0.0, Some(&d.get(&h, 100.0)))),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(h.state()["leftHeadroom"], json!(100.0));
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for _ in 0..10 {
        outcomes.push(h.tick_with_usage(&[
            ("1", u7(0.0, 0.0, Some(&d.get(&h, 500.0)))),
            ("2", u7(90.0, 0.0, Some(&d.get(&h, 100.0)))),
        ]));
        h.advance(301.0);
    }
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn the_clamp_stays_load_bearing_when_dominance_does_not_fire() {
    // active 60: dominance (100 > 123) false, the clamp (100 >= min(101,
    // 100)) true.
    let h = EngineHarness::standard();
    let st = state(json!({"lastSwitchFrom": "1", "leftHeadroom": 98.0, "leftRecoveryAt": null}));
    let recovered = h.engine.left_account_recovered(
        &st,
        &usage_map(&[("1", Some(usage(0.0, None)))]),
        &headroom(&[("1", Some(100.0))]),
        Some(60.0),
        &h.settings,
        h.now(),
        None,
        None,
        None,
    );
    assert!(recovered);
    // Premise: unclamped (`h >= 98 + SPENT_HEADROOM_PCT`), 100 would fail.
    let unclamped = 98.0 + SPENT_HEADROOM_PCT;
    assert!(100.0 < std::hint::black_box(unclamped));
}

#[test]
fn the_dominance_leg_does_not_silently_read_an_unreadable_active_as_no_dominance() {
    let h = EngineHarness::standard();
    let st = state(json!({"lastSwitchFrom": "2", "leftHeadroom": 40.0, "leftRecoveryAt": null}));
    let us = usage_map(&[("2", Some(usage(60.0, None)))]);
    let hr = headroom(&[("2", Some(40.0))]);
    let check = |active| {
        h.engine.left_account_recovered(
            &st,
            &us,
            &hr,
            active,
            &h.settings,
            h.now(),
            Some("1"),
            None,
            None,
        )
    };
    assert!(
        check(Some(2.0)),
        "premise: a readable, dominant active releases"
    );
    assert!(
        check(None),
        "an unreadable active must not flip the same peer to HOLD"
    );
}

#[test]
fn no_return_account_does_not_re_bar_an_already_recovered_peer_when_the_active_is_unreadable() {
    let h = EngineHarness::standard();
    let st = state(json!({"lastSwitchFrom": "2", "leftHeadroom": 40.0, "leftRecoveryAt": null}));
    let hr = headroom(&[("2", Some(40.0))]);
    let us = usage_from(&hr);
    for trigger in ["proactive", "consume-first"] {
        let readable = h.engine.no_return_account(
            trigger,
            &st,
            &hr,
            Some(2.0),
            true,
            &h.settings,
            None,
            &us,
            None,
        );
        let unreadable =
            h.engine
                .no_return_account(trigger, &st, &hr, None, true, &h.settings, None, &us, None);
        assert_eq!(readable, None, "premise: {trigger} releases when readable");
        assert_eq!(
            unreadable, None,
            "{trigger}: re-barred for an unreadable active"
        );
    }
}

#[test]
fn the_all_spent_recovery_leg_carries_its_own_hysteresis() {
    // Failover snapshot, both over the line: the peer's reset only 60 s
    // sooner than the active's is drift, not recovery.
    let h = harness_n(2);
    let st = state(json!({"lastSwitchFrom": "1", "leftHeadroom": null, "leftRecoveryAt": null}));
    let us = usage_map(&[
        ("1", Some(usage(95.0, Some(&at(&h, 3600.0))))),
        ("2", Some(usage(98.0, Some(&at(&h, 3660.0))))),
    ]);
    let recovered = h.engine.left_account_recovered(
        &st,
        &us,
        &headroom(&[("1", Some(5.0))]),
        Some(2.0),
        &h.settings,
        h.now(),
        Some("2"),
        None,
        None,
    );
    assert!(!recovered);
}

#[test]
fn the_dominance_fallback_does_not_fire_below_its_own_floor() {
    // Unreadable active, ordinary snapshot, peer at 5 pts: under its line,
    // so the landing fallback must not release it.
    let h = EngineHarness::standard();
    let st = state(json!({"lastSwitchFrom": "2", "leftHeadroom": 40.0, "leftRecoveryAt": null}));
    let recovered = h.engine.left_account_recovered(
        &st,
        &usage_map(&[("2", Some(usage(95.0, None)))]),
        &headroom(&[("2", Some(5.0))]),
        None,
        &h.settings,
        h.now(),
        Some("1"),
        None,
        None,
    );
    assert!(!recovered);
}

#[test]
fn no_return_accounts_unreadable_active_fallback_has_a_floor_too() {
    let h = EngineHarness::standard();
    let st = state(json!({"lastSwitchFrom": "2"}));
    let hr = headroom(&[("2", Some(5.0))]);
    let us = usage_from(&hr);
    assert_eq!(
        h.engine
            .no_return_account(
                "proactive",
                &st,
                &hr,
                None,
                true,
                &h.settings,
                None,
                &us,
                None
            )
            .as_deref(),
        Some("2")
    );
}

#[test]
fn a_reset_that_crept_nearer_is_not_a_recovery() {
    // Same headroom, the reset read 60 s nearer: inside
    // RECOVERY_HYSTERESIS_S, so the bar holds.
    let h = harness_n(2);
    let d = Anchors::default();
    let depart = at(&h, 500.0 * 3600.0);
    assert_eq!(
        h.tick_with_usage(&[("1", ua(96.0, &depart)), ("2", ua(92.0, &d.get(&h, 400.0)))]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    h.advance(3612.0);
    let mut outcomes = Vec::new();
    for _ in 0..10 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(96.0, &at(&h, 500.0 * 3600.0 - 3612.0 - 60.0))),
            ("2", ua(98.0, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    assert!(!outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn an_unschedulable_account_that_gained_a_reset_has_recovered() {
    // A departure reset stored as null means `inf`: gaining a near reset is
    // an improvement the headroom leg cannot see.
    let h = harness_n(2);
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[("1", U::pct(96.0)), ("2", ua(92.0, &d.get(&h, 400.0)))]),
        TickOutcome::Switched
    );
    assert!(
        h.state()["leftRecoveryAt"].is_null(),
        "premise: stored as null"
    );
    h.advance(3612.0);
    let mut outcomes = Vec::new();
    for _ in 0..10 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(96.0, &at(&h, 3600.0))),
            ("2", ua(98.0, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn a_switch_that_recorded_no_snapshot_still_releases() {
    // No departure snapshot (a pre-upgrade record) means release.
    let h = harness_n(2);
    let d = Anchors::default();
    mutate(&h, |st| {
        st.insert("lastSwitchFrom".into(), json!("2"));
        st.shift_remove("leftHeadroom");
        st.shift_remove("leftRecoveryAt");
    });
    assert!(!h.state().contains_key("leftHeadroom"));
    let mut outcomes = Vec::new();
    for _ in 0..20 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(97.0, &d.get(&h, 500.0))),
            ("2", ua(0.0, &d.get(&h, 400.0))),
        ]));
        h.advance(1801.0);
    }
    assert!(
        outcomes.contains(&TickOutcome::Switched),
        "{:?}",
        &outcomes[..6]
    );
}

#[test]
fn absence_of_a_snapshot_releases_even_a_poor_or_unreadable_peer() {
    let h = EngineHarness::standard();
    let st = state(json!({"lastSwitchFrom": "2"}));
    assert!(h.engine.left_account_recovered(
        &st,
        &usage_map(&[("2", Some(usage(96.0, None)))]),
        &headroom(&[("2", Some(4.0))]),
        Some(2.0),
        &h.settings,
        h.now(),
        None,
        None,
        None,
    ));
    assert!(h.engine.left_account_recovered(
        &st,
        &usage_map(&[("2", None)]),
        &headroom(&[("2", None)]),
        Some(2.0),
        &h.settings,
        h.now(),
        None,
        None,
        None,
    ));
}

#[test]
fn a_failover_departure_does_not_disarm_the_bar() {
    // A failover writes (null, null) with the keys present, which is not the
    // pre-upgrade "absent". The frozen 4-pt peer must stay barred while the
    // active burns down to a sliver.
    let h = harness_n(2);
    let d = Anchors::default();
    let frozen1 = d.get(&h, 500.0);
    failover_onto_two(&h, &d.get(&h, 400.0));
    assert_failover_snapshot(&h);
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for active_pct in [98.0, 98.2, 98.4, 99.0, 99.5, 99.9] {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(96.0, &frozen1)),
            ("2", ua(active_pct, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    assert!(!outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn a_failover_departure_still_unreadable_does_not_crash_or_release() {
    let h = harness_n(2);
    let d = Anchors::default();
    failover_onto_two(&h, &d.get(&h, 400.0));
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for _ in 0..10 {
        outcomes.push(h.tick_with_usage(&[("1", U::None), ("2", ua(98.0, &d.get(&h, 400.0)))]));
        h.advance(301.0);
    }
    assert!(!outcomes.contains(&TickOutcome::Error), "{outcomes:?}");
    assert!(!outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

/// After a failover onto 2, ten ticks with account 1 readable at `peer_pct`
/// resetting in 10 days and the active at `active_pct`.
fn failover_then_peer(peer_pct: f64, active_pct: f64) -> Vec<TickOutcome> {
    let h = harness_n(2);
    let d = Anchors::default();
    failover_onto_two(&h, &d.get(&h, 400.0));
    assert_failover_snapshot(&h);
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for _ in 0..10 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(peer_pct, &d.get(&h, 10.0))),
            ("2", ua(active_pct, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    outcomes
}

#[test]
fn a_failover_departure_releases_once_the_peer_is_readable_again() {
    let outcomes = failover_then_peer(0.0, 95.0);
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn a_failover_departure_releases_a_healthy_but_not_near_full_peer() {
    // The failover release is the landing test (under its own lines), not
    // an absolute near-full floor.
    let outcomes = failover_then_peer(30.0, 98.0);
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

#[test]
fn a_failover_departure_releases_when_the_peer_resets_first_in_the_all_spent_regime() {
    // All spent: the landing leg cannot fire, so the recovery leg (peer back
    // in 5 min against the active's 400 h) must.
    let h = harness_n(2);
    let d = Anchors::default();
    failover_onto_two(&h, &at(&h, 400.0 * 3600.0));
    assert_failover_snapshot(&h);
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for _ in 0..8 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(96.0, &at(&h, 300.0))),
            ("2", ua(98.0, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    assert!(outcomes.contains(&TickOutcome::Switched), "{outcomes:?}");
}

/// After a failover onto 2, one tick with the barred peer (4 pts, reset at
/// `peer_reset`) and the active at 98% with `active_reset`.
fn failover_recovery_case(
    label: &str,
    active_reset: impl Fn(&EngineHarness) -> Option<String>,
    peer_reset: impl Fn(&EngineHarness) -> String,
    expected: TickOutcome,
    expected_active: i64,
) {
    let h = harness_n(2);
    failover_onto_two(&h, &at(&h, 400.0 * 3600.0));
    h.advance(301.0);
    let active = match active_reset(&h) {
        Some(r) => ua(98.0, &r),
        None => U::pct(98.0),
    };
    let out = h.tick_with_usage(&[("1", ua(96.0, &peer_reset(&h))), ("2", active)]);
    assert_eq!(
        (out, h.active_number()),
        (expected, Some(expected_active)),
        "{label}: {:?}",
        h.reasons()
    );
}

#[test]
fn the_recovery_leg_requires_the_actives_reset_to_be_known_not_merely_absent() {
    let peer = |h: &EngineHarness| at(h, 400.0 * 3600.0);
    failover_recovery_case(
        "active reset UNREPORTED",
        |_| None,
        peer,
        TickOutcome::Blocked,
        2,
    );
    failover_recovery_case(
        "CONTROL active resets in 500h",
        // `_days_out(h, 500)` anchored at this tick's clock.
        |h| Some(at(h, 500.0 * 3600.0)),
        peer,
        TickOutcome::Switched,
        1,
    );
    failover_recovery_case(
        "CONTROL active resets in 10min",
        |h| Some(at(h, 600.0)),
        peer,
        TickOutcome::Blocked,
        2,
    );
}

#[test]
fn the_isfinite_guard_must_not_hold_when_a_near_peer_is_available() {
    // `inf` for an active with no or an elapsed reset is not "unknown,
    // hold" when the peer is back within RECOVERY_HORIZON_S.
    let near = |h: &EngineHarness| at(h, 3000.0);
    failover_recovery_case(
        "POS active 400h, peer ~50min",
        |h| Some(at(h, 400.0 * 3600.0)),
        near,
        TickOutcome::Switched,
        1,
    );
    failover_recovery_case(
        "NEG active 400h, peer only 60s sooner",
        |h| Some(at(h, 400.0 * 3600.0)),
        |h| at(h, 400.0 * 3600.0 - 60.0),
        TickOutcome::Blocked,
        2,
    );
    failover_recovery_case(
        "DMG-a active no resets_at, peer ~50min",
        |_| None,
        near,
        TickOutcome::Switched,
        1,
    );
    failover_recovery_case(
        "DMG-b active reset in the past, peer ~50min",
        |h| Some(at(h, -3600.0)),
        near,
        TickOutcome::Switched,
        1,
    );
}

/// A clock that reads `first` until the tick has emitted its poll event and
/// read the clock once more (the ranking's `now`), then `later`: what a
/// second, independent read after the ranking would see.
struct SplitClock {
    first: f64,
    later: f64,
    polled: Arc<AtomicBool>,
    after_poll: AtomicUsize,
}

impl std::fmt::Debug for SplitClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SplitClock")
    }
}

impl Clock for SplitClock {
    fn now(&self) -> SystemTime {
        let t = if self.polled.load(Ordering::SeqCst)
            && self.after_poll.fetch_add(1, Ordering::SeqCst) >= 1
        {
            self.later
        } else {
            self.first
        };
        SystemTime::UNIX_EPOCH + Duration::from_secs_f64(t)
    }
    fn sleep(&self, _d: Duration) {}
}

#[test]
fn left_snapshot_uses_the_ranking_now_not_a_fresh_clock_read() {
    // The departure snapshot must reuse the ranking's `now`: a later read
    // can tip a reset still ahead at ranking time into the past, turning a
    // real `leftRecoveryAt` into null.
    let h = harness_n(2);
    let ranking_now = T0;
    let reset_at = iso_at(ranking_now + 100.0);
    let polled = Arc::new(AtomicBool::new(false));
    let flag = polled.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut engine = AutoSwitchEngine::new(
        h.sw.clone(),
        h.settings.clone(),
        move |e| {
            if matches!(e.kind, EventKind::Poll { .. }) {
                flag.store(true, Ordering::SeqCst);
            }
            sink.lock().unwrap().push(e.clone());
        },
        false,
        None,
    );
    engine.clock = Arc::new(SplitClock {
        first: ranking_now,
        later: ranking_now + 200.0,
        polled,
        after_poll: AtomicUsize::new(0),
    });
    let entries: BTreeMap<String, _> = [("1", U::pct_at(95.0, &reset_at)), ("2", U::pct(10.0))]
        .iter()
        .map(|(n, v)| ((*n).to_owned(), entry_for(v, ranking_now)))
        .collect();
    engine
        .hooks
        .set_entries(Some(Arc::new(move |_, _, _| Ok(entries.clone()))));
    assert_eq!(
        engine.tick(),
        TickOutcome::Switched,
        "{:?}",
        events.lock().unwrap()
    );
    assert_eq!(
        engine.read_state()["leftRecoveryAt"],
        json!(ranking_now + 100.0)
    );
}

#[test]
fn the_all_spent_stall_above_is_the_floor_not_the_fleet() {
    // Control: the identical fleet with the failover snapshot stripped to the
    // pre-upgrade shape switches on the next tick.
    let h = harness_n(2);
    let d = Anchors::default();
    failover_onto_two(&h, &at(&h, 400.0 * 3600.0));
    mutate(&h, |st| {
        st.shift_remove("leftHeadroom");
        st.shift_remove("leftRecoveryAt");
    });
    assert!(!h.state().contains_key("leftHeadroom"));
    h.advance(301.0);
    let outcome = h.tick_with_usage(&[
        ("1", ua(96.0, &at(&h, 300.0))),
        ("2", ua(98.0, &d.get(&h, 400.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
}

#[test]
fn a_failover_hold_still_escapes_at_limit() {
    // The failover hold blocks the proactive return, never an at-limit escape.
    let h = harness_n(2);
    let d = Anchors::default();
    failover_onto_two(&h, &d.get(&h, 400.0));
    assert_failover_snapshot(&h);
    h.advance(301.0);
    let mut outcomes = Vec::new();
    for _ in 0..3 {
        outcomes.push(h.tick_with_usage(&[
            ("1", ua(96.0, &d.get(&h, 500.0))),
            ("2", ua(98.0, &d.get(&h, 400.0))),
        ]));
        h.advance(301.0);
    }
    assert!(
        !outcomes.contains(&TickOutcome::Switched),
        "premise: {outcomes:?}"
    );
    let outcome = h.tick_with_usage(&[
        ("1", ua(0.0, &d.get(&h, 500.0))),
        ("2", ua(100.0, &d.get(&h, 400.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn the_ratio_release_changes_where_the_engine_lands() {
    // The barred account holds 8x the active's headroom: the release sends
    // the engine there (80 pts), not to the 30-pt third peer.
    let h = harness_n(3);
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(92.0, &d.get(&h, 500.0))),
            ("2", ua(10.0, &d.get(&h, 400.0))),
            ("3", ua(70.0, &d.get(&h, 300.0))),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    h.advance(301.0);
    assert_eq!(
        h.tick_with_usage(&[
            ("1", ua(20.0, &d.get(&h, 500.0))),
            ("2", ua(90.0, &d.get(&h, 400.0))),
            ("3", ua(70.0, &d.get(&h, 300.0))),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn the_bar_is_recomputed_on_the_phase_two_snapshot() {
    // Phase A serves stale numbers (left 20 pts vs active 30: barred), the
    // phase-2 refetch fresh ones (left 90 vs active 15: released). The bar
    // must be re-asked on the fresh snapshot.
    let h = harness_n_with(3, |s| s.strategy = "consume-first".into());
    let d = Anchors::default();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", u7(20.0, 20.0, Some(&d.get(&h, 500.0)))),
            ("2", u7(5.0, 5.0, Some(&d.get(&h, 10.0)))),
            ("3", u7(5.0, 5.0, Some(&d.get(&h, 400.0)))),
        ]),
        TickOutcome::Switched
    );
    assert_eq!(h.active_number(), Some(2));
    h.advance(301.0);
    let stale = vec![
        ("1", u7(80.0, 80.0, Some(&d.get(&h, 10.0)))),
        ("2", u7(70.0, 70.0, Some(&d.get(&h, 500.0)))),
        ("3", u7(60.0, 60.0, Some(&d.get(&h, 400.0)))),
    ];
    let fresh = vec![
        ("1", u7(10.0, 10.0, Some(&d.get(&h, 10.0)))),
        ("2", u7(85.0, 85.0, Some(&d.get(&h, 500.0)))),
        ("3", u7(60.0, 60.0, Some(&d.get(&h, 400.0)))),
    ];
    let to_entries = |rows: &[(&str, U)], now: f64| -> BTreeMap<String, _> {
        rows.iter()
            .map(|(n, v)| ((*n).to_owned(), entry_for(v, now)))
            .collect()
    };
    let now = h.now();
    let (stale, fresh) = (to_entries(&stale, now), to_entries(&fresh, now));
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |_, fetch, _| {
            // The phase-2 escalation is the only call asking for the whole fleet.
            Ok(if fetch.is_some_and(|f| f.len() >= 3) {
                fresh.clone()
            } else {
                stale.clone()
            })
        })));
    assert_eq!(h.engine.tick(), TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn a_materially_better_peer_still_wins() {
    // The escape survives: 2 points left against 10 is a real move.
    let h = EngineHarness::standard();
    let d = Anchors::default();
    let outcome = h.tick_with_usage(&[
        ("1", ua(98.0, &d.get(&h, 109.0))),
        ("2", ua(90.0, &d.get(&h, 80.0))),
        ("3", ua(99.0, &d.get(&h, 50.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}
