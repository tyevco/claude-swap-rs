//! `tests/test_autoswitch_landing_room.py`: where `auto` lands. An
//! opportunistic move needs room; an escape prefers a healthy target.
//!
//! Replays one machine's log (`--threshold 90 --strategy consume-first`, five
//! accounts): consume-first moved onto an account five points under its line
//! and the cooldown then held it there while it ran out; the at-limit escape
//! ranked by weekly reset alone and landed on an account already over its
//! weekly line while one with real room was available.

use serde_json::{Value, json};

use crate::autoswitch::rank::RankArgs;
use crate::autoswitch::testkit::{EngineHarness, U};
use crate::autoswitch::{Reading, TickOutcome};
use crate::settings::AutoSwitchSettings;

pub(super) const R_SOON: &str = "2024-01-05T00:00:00Z";
pub(super) const R_LATER: &str = "2024-01-08T00:00:00Z";
pub(super) const R_LATEST: &str = "2024-01-10T00:00:00Z";

/// `_usage7(pct5, pct7, reset7)`.
pub(super) fn usage7(pct5: f64, pct7: f64, reset7: Option<&str>) -> Value {
    let mut seven = json!({"pct": pct7});
    if let Some(r) = reset7 {
        seven["resets_at"] = json!(r);
    }
    json!({"five_hour": {"pct": pct5}, "seven_day": seven})
}

fn u7(pct5: f64, pct7: f64, reset7: &str) -> U {
    U::val(usage7(pct5, pct7, Some(reset7)))
}

fn harness(n: i64) -> EngineHarness {
    let h = EngineHarness::with(|s| s.strategy = "consume-first".into());
    for num in 1..=n {
        let letter = &"abcde"[(num - 1) as usize..num as usize];
        h.seed(num, &format!("{letter}@example.com"));
    }
    h.make_live("a@example.com", 1);
    h
}

/// `_fleet(n, lines, **settings)`: consume-first unless set, #1 active.
fn fleet(
    n: i64,
    lines: &[(i64, f64)],
    edit: impl FnOnce(&mut AutoSwitchSettings),
) -> EngineHarness {
    let mut h = EngineHarness::with(|s| {
        s.strategy = "consume-first".into();
        edit(s);
    });
    for num in 1..=n {
        h.seed(num, &format!("{num}@example.com"));
    }
    h.make_live("1@example.com", 1);
    for (num, line) in lines {
        h.set_record(*num, "threshold", json!(line));
    }
    h.rebuild(false);
    h
}

fn th(t: f64) -> impl FnOnce(&mut AutoSwitchSettings) {
    move |s| s.threshold = t
}

fn th_weekly(t: f64, w: f64) -> impl FnOnce(&mut AutoSwitchSettings) {
    move |s| {
        s.threshold = t;
        s.weekly_threshold = Some(w);
    }
}

fn fable(pct5: f64, pct7: f64, fable: f64, reset7: &str) -> U {
    U::val(json!({
        "five_hour": {"pct": pct5},
        "seven_day": {"pct": pct7, "resets_at": reset7},
        "scoped": [{"name": "Fable", "pct": fable, "resets_at": reset7}],
    }))
}

fn switches(h: &EngineHarness) -> Vec<(String, i64)> {
    h.switches()
}

fn sw(trigger: &str, n: i64) -> Vec<(String, i64)> {
    vec![(trigger.to_owned(), n)]
}

// -- TestConsumeFirstNeedsRoom --------------------------------------------------

#[test]
fn does_not_move_onto_an_account_a_few_points_under_its_line() {
    let h = harness(2);
    let outcome = h.tick_with_usage(&[
        ("1", u7(16.0, 2.0, R_LATEST)),
        ("2", u7(85.0, 51.0, R_SOON)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.reasons(), vec!["already-consuming-soonest"]);
}

#[test]
fn still_moves_onto_a_sooner_account_with_room() {
    let h = harness(2);
    let outcome = h.tick_with_usage(&[
        ("1", u7(16.0, 2.0, R_LATEST)),
        ("2", u7(70.0, 51.0, R_SOON)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn the_room_bar_is_the_hysteresis_margin() {
    let h = harness(2);
    assert_eq!(
        h.tick_with_usage(&[
            ("1", u7(16.0, 2.0, R_LATEST)),
            ("2", u7(81.0, 51.0, R_SOON))
        ]),
        TickOutcome::NoAction
    );
    h.clear_events();
    assert_eq!(
        h.tick_with_usage(&[
            ("1", u7(16.0, 2.0, R_LATEST)),
            ("2", u7(80.0, 51.0, R_SOON))
        ]),
        TickOutcome::Switched
    );
}

#[test]
fn the_weekly_window_counts_too() {
    let h = harness(2);
    let outcome = h.tick_with_usage(&[
        ("1", u7(16.0, 2.0, R_LATEST)),
        ("2", u7(10.0, 85.0, R_SOON)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
}

// -- TestForcedMovePrefersRoom --------------------------------------------------

#[test]
fn over_its_line_it_prefers_a_target_with_room_to_a_sooner_one_without() {
    let h = harness(3);
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATER)),
        ("2", u7(85.0, 40.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn with_room_everywhere_the_sooner_reset_still_wins() {
    let h = harness(3);
    h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATER)),
        ("2", u7(50.0, 40.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn with_no_target_that_has_room_it_still_moves() {
    let h = harness(2);
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATER)),
        ("2", u7(85.0, 40.0, R_SOON)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn a_weekly_first_forced_move_prefers_room_too() {
    let h = fleet(3, &[], |s| {
        s.strategy = "weekly-first".into();
        s.threshold = 90.0;
    });
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATER)),
        ("2", u7(85.0, 40.0, R_SOON)),
        ("3", u7(10.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

// -- TestAtLimitEscapePrefersHealthy ----------------------------------------------

#[test]
fn escapes_to_the_account_with_room_not_the_one_over_its_line() {
    let h = harness(3);
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 52.0, R_LATER)),
        ("2", u7(0.0, 91.0, R_SOON)),
        ("3", u7(16.0, 2.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
    assert_eq!(switches(&h)[0].0, "at-limit");
}

#[test]
fn among_healthy_targets_the_strategy_still_decides() {
    let h = harness(3);
    h.tick_with_usage(&[
        ("1", u7(100.0, 52.0, R_LATER)),
        ("2", u7(20.0, 40.0, R_SOON)),
        ("3", u7(16.0, 2.0, R_LATEST)),
    ]);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn with_only_accounts_over_their_lines_it_still_escapes() {
    let h = harness(3);
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 52.0, R_LATER)),
        ("2", u7(0.0, 91.0, R_SOON)),
        ("3", u7(0.0, 95.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert!(matches!(h.active_number(), Some(2 | 3)));
}

// -- TestIssue305 ---------------------------------------------------------------------

#[test]
fn issue_305_fails_over_to_the_account_with_room() {
    let h = fleet(3, &[], |s| {
        s.threshold = 90.0;
        s.model = Some("Fable".into());
    });
    let usage = || {
        [
            ("1", U::None),
            ("2", fable(1.0, 3.0, 2.0, R_LATEST)),
            ("3", fable(0.0, 73.0, 94.0, R_SOON)),
        ]
    };
    h.tick_with_usage(&usage());
    h.tick_with_usage(&usage());
    assert_eq!(h.tick_with_usage(&usage()), TickOutcome::Switched);
    assert_eq!(switches(&h), sw("failover", 2));
}

// -- TestIssue305MixedCase ------------------------------------------------------------

#[test]
fn mixed_case_escapes_to_the_account_under_every_line() {
    let h = fleet(3, &[], th_weekly(95.0, 90.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 50.0, R_LATER)),
        ("2", u7(0.0, 98.0, R_SOON)),
        ("3", u7(10.0, 4.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(switches(&h), sw("at-limit", 3));
}

#[test]
fn half_a_point_under_the_weekly_line_is_not_room() {
    let h = fleet(3, &[], th_weekly(95.0, 90.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 50.0, R_LATER)),
        ("2", u7(0.0, 89.5, R_SOON)),
        ("3", u7(10.0, 4.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(switches(&h), sw("at-limit", 3));
}

// -- TestASecondLogSamePattern ----------------------------------------------------------

#[test]
fn lands_on_the_account_with_room_not_the_soonest_reset() {
    let h = fleet(4, &[], th(98.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 98.0, R_SOON)),
        ("3", u7(0.0, 98.0, R_SOON)),
        ("4", u7(0.0, 44.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(switches(&h), sw("at-limit", 4));
}

#[test]
fn a_tenth_under_the_line_is_not_room() {
    let h = fleet(3, &[], th(98.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 97.9, R_SOON)),
        ("3", u7(0.0, 44.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

// -- TestAConsumeFirstEscapeWantsRoom ---------------------------------------------------

#[test]
fn with_room_to_spare_the_strategy_still_decides() {
    let h = fleet(3, &[], th_weekly(90.0, 98.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 80.0, R_SOON)),
        ("3", u7(0.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn room_to_spare_beats_more_raw_headroom_without_it() {
    let h = fleet(3, &[], th_weekly(90.0, 98.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 86.0, R_SOON)),
        ("3", u7(85.0, 0.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn without_room_the_most_raw_headroom() {
    let h = fleet(3, &[], th(98.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 97.0, R_SOON)),
        ("3", u7(0.0, 94.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn under_its_lines_still_beats_over_a_line() {
    let h = fleet(3, &[], th_weekly(90.0, 98.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 97.9, R_SOON)),
        ("3", u7(90.0, 5.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn an_escape_over_a_line_would_cost_a_second_move() {
    let h = fleet(3, &[], th_weekly(90.0, 98.0));
    h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 97.9, R_SOON)),
        ("3", u7(90.0, 5.0, R_LATEST)),
    ]);
    for advance in [60.0, 301.0, 60.0] {
        h.advance(advance);
        h.tick_with_usage(&[
            ("1", u7(100.0, 74.0, R_LATER)),
            ("2", u7(0.0, 97.9, R_SOON)),
            ("3", u7(92.0, 5.0, R_LATEST)),
        ]);
    }
    assert_eq!(switches(&h), sw("at-limit", 2));
}

#[test]
fn an_accounts_own_lower_line_is_still_a_line() {
    let h = fleet(3, &[(3, 60.0)], th(98.0));
    h.tick_with_usage(&[
        ("1", u7(100.0, 50.0, R_LATER)),
        ("2", u7(0.0, 97.0, R_SOON)),
        ("3", u7(0.0, 62.0, R_LATEST)),
    ]);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn under_its_own_lower_line_it_is_the_roomier() {
    let h = fleet(3, &[(3, 60.0)], th(98.0));
    h.tick_with_usage(&[
        ("1", u7(100.0, 50.0, R_LATER)),
        ("2", u7(0.0, 97.0, R_SOON)),
        ("3", u7(0.0, 55.0, R_LATEST)),
    ]);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn with_no_hysteresis_a_target_at_its_line_is_not_room() {
    let h = fleet(3, &[], |s| {
        s.threshold = 90.0;
        s.hysteresis_pct = 0.0;
    });
    h.tick_with_usage(&[
        ("1", u7(100.0, 50.0, R_LATER)),
        ("2", u7(90.0, 20.0, R_SOON)),
        ("3", u7(0.0, 60.0, R_LATEST)),
    ]);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn still_escapes_when_nothing_has_room() {
    let h = fleet(3, &[], th(98.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 99.5, R_SOON)),
        ("3", u7(0.0, 97.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn failover_ranks_the_same_way() {
    let h = fleet(3, &[], th(98.0));
    let usage = || {
        [
            ("1", U::None),
            ("2", u7(0.0, 97.9, R_SOON)),
            ("3", u7(0.0, 44.0, R_LATEST)),
        ]
    };
    h.tick_with_usage(&usage());
    h.tick_with_usage(&usage());
    assert_eq!(h.tick_with_usage(&usage()), TickOutcome::Switched);
    assert_eq!(switches(&h), sw("failover", 3));
}

// -- TestABestEscapeKeepsItsKey ---------------------------------------------------------

#[test]
fn best_escape_line_headroom_not_a_room_bar() {
    let h = fleet(3, &[], |s| {
        s.threshold = 90.0;
        s.weekly_threshold = Some(98.0);
        s.strategy = "best".into();
    });
    h.tick_with_usage(&[
        ("1", u7(100.0, 50.0, R_LATER)),
        ("2", u7(0.0, 88.0, R_SOON)),
        ("3", u7(80.1, 2.0, R_LATEST)),
    ]);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn best_escape_under_its_lines_beats_over_a_line() {
    let h = fleet(3, &[], |s| {
        s.threshold = 90.0;
        s.weekly_threshold = Some(98.0);
        s.strategy = "best".into();
    });
    h.tick_with_usage(&[
        ("1", u7(100.0, 74.0, R_LATER)),
        ("2", u7(0.0, 97.9, R_SOON)),
        ("3", u7(90.0, 5.0, R_LATEST)),
    ]);
    assert_eq!(h.active_number(), Some(2));
}

// -- TestRoomIsCountedInEachWindowsOwnPoints ----------------------------------------------

#[test]
fn ten_points_under_a_98_weekly_line_is_room() {
    let h = fleet(2, &[], th_weekly(90.0, 98.0));
    let outcome =
        h.tick_with_usage(&[("1", u7(16.0, 2.0, R_LATEST)), ("2", u7(0.0, 88.0, R_SOON))]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn nine_points_under_it_is_not() {
    let h = fleet(2, &[], th_weekly(90.0, 98.0));
    let outcome =
        h.tick_with_usage(&[("1", u7(16.0, 2.0, R_LATEST)), ("2", u7(0.0, 89.0, R_SOON))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn eight_points_under_a_lower_account_line_is_not_room() {
    let h = fleet(2, &[(2, 60.0)], th(90.0));
    let outcome =
        h.tick_with_usage(&[("1", u7(16.0, 2.0, R_LATEST)), ("2", u7(0.0, 52.0, R_SOON))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn ten_points_under_a_lower_account_line_is() {
    let h = fleet(2, &[(2, 60.0)], th(90.0));
    let outcome =
        h.tick_with_usage(&[("1", u7(16.0, 2.0, R_LATEST)), ("2", u7(0.0, 50.0, R_SOON))]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn a_forced_move_prefers_real_room() {
    let h = fleet(3, &[(2, 60.0)], th(90.0));
    let outcome = h.tick_with_usage(&[
        ("1", u7(95.0, 20.0, R_LATER)),
        ("2", u7(0.0, 52.0, R_SOON)),
        ("3", u7(60.0, 10.0, R_LATEST)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

// -- TestRoomWithoutAWindow -----------------------------------------------------------------

#[test]
fn room_without_a_window_falls_back_to_the_single_line_against_raw_headroom() {
    let h = fleet(3, &[], th(90.0));
    let usage = [
        (
            "1".to_owned(),
            Reading::Usage(usage7(95.0, 50.0, Some(R_LATER))),
        ),
        ("2".to_owned(), Reading::Unknown),
        (
            "3".to_owned(),
            Reading::Usage(usage7(0.0, 85.0, Some(R_SOON))),
        ),
    ]
    .into_iter()
    .collect();
    let headroom = [("1", 5.0), ("2", 60.0), ("3", 15.0)]
        .into_iter()
        .map(|(n, v)| (n.to_owned(), Some(v)))
        .collect();
    let cands = vec!["2".to_owned(), "3".to_owned()];
    let (ordered, _, _) = h.engine.rank_candidates(&RankArgs {
        trigger: "proactive",
        consume_first: true,
        oauth_candidates: &cands,
        no_return: None,
        usage: &usage,
        headroom: &headroom,
        current: "1",
        active_headroom: Some(5.0),
        settings: &h.settings,
        now: h.now(),
        thresholds: None,
    });
    assert_eq!(ordered, vec!["2", "3"]);
}
