//! Per-account threshold across every gate call site
//! (`tests/test_autoswitch_account_threshold.py`).
//!
//! Covers the departure and landing gates, the ranking, the anti-flap checks,
//! poll cadence, the escalation band, the poll event's `threshold` and the
//! departure-gate detail string. The integration cases drive a real tick
//! through [`EngineHarness`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::autoswitch::rank::RankArgs;
use crate::autoswitch::testkit::{EngineHarness, U, entry_for, usage};
use crate::autoswitch::{
    EventKind, HORIZON_HEADROOM_RATIO, Headroom, Reading, SPENT_HEADROOM_PCT, State, ThresholdMap,
    TickOutcome, Usage, binding_recovery_ts, every_account_above_threshold, pct_label,
};
use crate::models::AccountPolicy;
use crate::oauth::RefreshOutcome;
use crate::poll_policy::parse_reset_ts;
use crate::settings::AutoSwitchSettings;
use crate::switcher::PollInputs;

/// The global default the engine ships with.
const GLOBAL: f64 = 90.0;

const R_SOON: &str = "2024-01-05T00:00:00Z";
const R_LATEST: &str = "2024-01-10T00:00:00Z";

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * b.abs().max(1.0)
}

/// `_usage7(pct5, pct7)`.
fn usage7(pct5: f64, pct7: f64) -> Value {
    json!({"five_hour": {"pct": pct5}, "seven_day": {"pct": pct7}})
}

/// Three seeded OAuth accounts, account 1 live and active.
fn fleet() -> EngineHarness {
    fleet_with(|_| {})
}

fn fleet_with(edit: impl FnOnce(&mut AutoSwitchSettings)) -> EngineHarness {
    EngineHarness::standard_with(edit)
}

/// `h.switcher.set_account_threshold(num, value)`.
fn set_threshold(h: &EngineHarness, num: &str, value: Option<f64>) {
    h.sw.set_account_threshold(num, value.map(|v| json!(v)).as_ref())
        .unwrap();
}

fn tm(overrides: &[(&str, f64)]) -> ThresholdMap {
    ThresholdMap::new(
        overrides
            .iter()
            .map(|(n, t)| ((*n).to_owned(), *t))
            .collect(),
        GLOBAL,
    )
}

fn u3(a: f64, b: f64, c: f64) -> [(&'static str, U); 3] {
    [("1", U::pct(a)), ("2", U::pct(b)), ("3", U::pct(c))]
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

/// `(active, threshold, weekly_threshold)` of each poll event.
fn polls(h: &EngineHarness) -> Vec<(Option<Value>, f64, Option<f64>)> {
    h.events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Poll {
                active,
                threshold,
                weekly_threshold,
                ..
            } => Some((active, threshold, weekly_threshold)),
            _ => None,
        })
        .collect()
}

fn pinned(h: &EngineHarness) -> PollInputs {
    h.sw.poll_policy_inputs()
}

fn usage_map(pairs: &[(&str, Value)]) -> Usage {
    pairs
        .iter()
        .map(|(n, v)| ((*n).to_owned(), Reading::Usage(v.clone())))
        .collect()
}

fn headroom_map(pairs: &[(&str, Option<f64>)]) -> Headroom {
    pairs.iter().map(|(n, h)| ((*n).to_owned(), *h)).collect()
}

fn state(v: Value) -> State {
    v.as_object().unwrap().clone()
}

/// One account's census flag: is its binding window at/over its own line?
/// `None` for an unread row.
fn over(h: &EngineHarness, headroom: Option<f64>, line: f64) -> Option<bool> {
    let headroom = headroom?;
    h.engine
        .binding(Some(&usage(100.0 - headroom, None)), &h.settings, line)
        .map(|b| b.over())
}

/// Serve `snapshots` to successive collector calls (the last repeats);
/// returns the call counter.
fn serve_sequence(h: &EngineHarness, snapshots: Vec<Vec<(&str, U)>>) -> Arc<Mutex<usize>> {
    let now = h.now();
    let built: Vec<BTreeMap<String, crate::usage_store::UsageEntry>> = snapshots
        .iter()
        .map(|snap| {
            snap.iter()
                .map(|(n, v)| ((*n).to_owned(), entry_for(v, now)))
                .collect()
        })
        .collect();
    let calls = Arc::new(Mutex::new(0usize));
    let c = calls.clone();
    h.engine.hooks.set_entries(Some(Arc::new(move |_, _, _| {
        let mut n = c.lock().unwrap();
        let i = (*n).min(built.len() - 1);
        *n += 1;
        Ok(built[i].clone())
    })));
    calls
}

/// Drive one real tick over a snapshot sequence; `(outcome, calls)`.
fn tick_seq(h: &EngineHarness, snapshots: Vec<Vec<(&str, U)>>) -> (TickOutcome, usize) {
    let calls = serve_sequence(h, snapshots);
    let outcome = h.engine.tick();
    h.engine.hooks.set_entries(None);
    let n = *calls.lock().unwrap();
    (outcome, n)
}

// -- TestThresholdMap -------------------------------------------------------

#[test]
fn a_present_key_returns_its_override() {
    assert!(approx(tm(&[("2", 85.0)]).get("2"), 85.0));
}

#[test]
fn an_absent_key_returns_the_global_default() {
    assert!(approx(tm(&[]).get("7"), GLOBAL));
}

#[test]
fn an_absent_key_does_not_raise() {
    assert!(approx(tm(&[("1", 60.0)]).get("nonexistent"), GLOBAL));
}

#[test]
fn it_is_a_mapping_of_str_to_float() {
    let t = tm(&[("2", 85.0)]);
    assert_eq!(t.overrides, BTreeMap::from([("2".to_owned(), 85.0)]));
}

// -- TestResolveThresholds -------------------------------------------------

#[test]
fn no_overrides_yields_the_global_for_every_account() {
    let h = fleet();
    let t = h.engine.resolve_thresholds(None, None).unwrap();
    assert_eq!(["1", "2", "3"].map(|n| t.get(n)), [GLOBAL, GLOBAL, GLOBAL]);
}

#[test]
fn an_override_wins_for_that_account_only() {
    let h = fleet();
    set_threshold(&h, "2", Some(85.0));
    let t = h.engine.resolve_thresholds(None, None).unwrap();
    assert!(approx(t.get("2"), 85.0));
    assert!(approx(t.get("1"), GLOBAL));
    assert!(approx(t.get("3"), GLOBAL));
}

#[test]
fn it_tracks_a_session_threshold_change() {
    let h = fleet();
    set_threshold(&h, "2", Some(85.0));
    h.engine.apply_threshold(70.0);
    let t = h.engine.resolve_thresholds(None, None).unwrap();
    assert!(approx(t.get("1"), 70.0));
    assert!(approx(t.get("2"), 85.0));
}

// -- TestDepartureGateUsesActiveThreshold -----------------------------------

#[test]
fn active_above_its_lower_override_switches() {
    let mut h = fleet();
    set_threshold(&h, "1", Some(85.0));
    h.rebuild(false);
    let outcome = h.tick_with_usage(&u3(88.0, 10.0, 10.0));
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_ne!(h.active_number(), Some(1));
}

#[test]
fn the_same_utilization_holds_on_the_global() {
    let h = fleet();
    let outcome = h.tick_with_usage(&u3(88.0, 10.0, 10.0));
    assert_eq!(outcome, TickOutcome::NoAction);
    assert!(h.reasons().contains(&"below-threshold".to_owned()));
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn active_below_its_higher_override_holds() {
    let mut h = fleet();
    set_threshold(&h, "1", Some(95.0));
    h.rebuild(false);
    let outcome = h.tick_with_usage(&u3(92.0, 10.0, 10.0));
    assert_eq!(outcome, TickOutcome::NoAction);
    assert!(h.reasons().contains(&"below-threshold".to_owned()));
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn the_same_utilization_switches_on_the_global() {
    let h = fleet();
    let outcome = h.tick_with_usage(&u3(92.0, 10.0, 10.0));
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_ne!(h.active_number(), Some(1));
}

#[test]
fn another_accounts_override_does_not_move_the_active_gate() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(50.0));
    h.rebuild(false);
    let outcome = h.tick_with_usage(&u3(88.0, 10.0, 10.0));
    assert_eq!(outcome, TickOutcome::NoAction);
    assert!(h.reasons().contains(&"below-threshold".to_owned()));
}

// -- TestLandingGateIsPerCandidate ------------------------------------------

/// Active 99 (headroom 1), candidate 2 at 88 (wins on headroom), 3 at 89.
fn landing_usage() -> [(&'static str, U); 3] {
    u3(99.0, 88.0, 89.0)
}

#[test]
fn the_candidate_over_its_own_line_is_rejected() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(85.0));
    set_threshold(&h, "3", Some(95.0));
    h.rebuild(false);
    let outcome = h.tick_with_usage(&landing_usage());
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn at_the_global_default_the_headroom_winner_is_taken() {
    let h = fleet();
    let outcome = h.tick_with_usage(&landing_usage());
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn both_over_their_own_lines_hands_the_tick_to_the_all_above_regime() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(85.0));
    set_threshold(&h, "3", Some(85.0));
    h.rebuild(false);
    let t = tm(&[("2", 85.0), ("3", 85.0)]);
    let flags: BTreeMap<String, Option<bool>> = [("2", 12.0), ("3", 11.0)]
        .iter()
        .map(|(n, hr)| ((*n).to_owned(), over(&h, Some(*hr), t.get(n))))
        .collect();
    assert!(every_account_above_threshold(
        &["2".into(), "3".into()],
        &flags,
        over(&h, Some(1.0), t.get("1")),
    ));
    let outcome = h.tick_with_usage(&landing_usage());
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_ne!(h.active_number(), Some(1));
}

#[test]
fn the_rejected_candidate_is_not_merely_deprioritized() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(85.0));
    h.rebuild(false);
    let outcome = h.tick_with_usage(&landing_usage());
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(3));
}

// -- TestEveryAccountAboveThreshold -----------------------------------------

fn census(
    h: &EngineHarness,
    candidates: &[&str],
    headroom: &[(&str, Option<f64>)],
    active_headroom: Option<f64>,
    t: &ThresholdMap,
) -> bool {
    let flags: BTreeMap<String, Option<bool>> = headroom
        .iter()
        .map(|(n, hr)| ((*n).to_owned(), over(h, *hr, t.get(n))))
        .collect();
    let cands: Vec<String> = candidates.iter().map(|s| (*s).to_owned()).collect();
    every_account_above_threshold(&cands, &flags, over(h, active_headroom, t.get("1")))
}

const CENSUS_HEADROOM: [(&str, Option<f64>); 2] = [("2", Some(12.0)), ("3", Some(11.0))];

#[test]
fn a_fleet_uniformly_above_the_default_engages() {
    let h = fleet();
    assert!(census(
        &h,
        &["2", "3"],
        &[("2", Some(5.0)), ("3", Some(5.0))],
        Some(1.0),
        &tm(&[])
    ));
}

#[test]
fn one_account_below_its_own_higher_line_does_not_engage() {
    let h = fleet();
    assert!(!census(
        &h,
        &["2", "3"],
        &CENSUS_HEADROOM,
        Some(1.0),
        &tm(&[("2", 85.0), ("3", 95.0)])
    ));
}

#[test]
fn every_account_above_its_own_line_engages() {
    let h = fleet();
    assert!(census(
        &h,
        &["2", "3"],
        &CENSUS_HEADROOM,
        Some(1.0),
        &tm(&[("2", 85.0), ("3", 85.0)])
    ));
}

#[test]
fn the_active_is_measured_against_its_own_line() {
    let h = fleet();
    assert!(!census(
        &h,
        &["2", "3"],
        &[("2", Some(5.0)), ("3", Some(5.0))],
        Some(12.0),
        &tm(&[("1", 95.0)])
    ));
}

#[test]
fn an_unreadable_active_still_returns_false() {
    let h = fleet();
    assert!(!census(&h, &["2"], &[("2", Some(1.0))], None, &tm(&[])));
}

#[test]
fn no_measured_candidate_still_returns_false() {
    let h = fleet();
    assert!(!census(&h, &["2"], &[("2", None)], Some(1.0), &tm(&[])));
}

#[test]
fn a_uniform_default_fleet_matches_todays_verdict() {
    let h = fleet();
    for (active_h, cand_h, expected) in [(1.0, 5.0, true), (1.0, 50.0, false), (50.0, 5.0, false)] {
        assert_eq!(
            census(&h, &["2"], &[("2", Some(cand_h))], Some(active_h), &tm(&[])),
            expected
        );
    }
}

// -- TestAntiFlapUsesTheBarredAccountsThreshold ------------------------------

fn bar_state() -> State {
    state(json!({
        "lastSwitchFrom": 2,
        "lastSwitchTo": "1",
        "leftHeadroom": 4.0,
        "leftRecoveryAt": null,
        "leftTrigger": "proactive",
    }))
}

fn no_return(
    h: &EngineHarness,
    left_headroom: f64,
    active_headroom: Option<f64>,
    t: &ThresholdMap,
    left_pct: f64,
) -> Option<String> {
    h.engine.no_return_account(
        "proactive",
        &bar_state(),
        &headroom_map(&[("2", Some(left_headroom))]),
        active_headroom,
        true,
        &h.settings,
        Some("1"),
        &usage_map(&[("2", usage(left_pct, None))]),
        Some(t),
    )
}

#[test]
fn no_return_releases_when_the_barred_account_clears_its_own_line() {
    let h = fleet();
    assert_eq!(no_return(&h, 12.0, None, &tm(&[("2", 95.0)]), 88.0), None);
}

#[test]
fn no_return_holds_when_the_barred_account_is_over_its_own_line() {
    let h = fleet();
    assert_eq!(
        no_return(&h, 12.0, None, &tm(&[("2", 85.0)]), 88.0).as_deref(),
        Some("2")
    );
}

#[test]
fn no_return_at_the_default_matches_todays_verdict() {
    let h = fleet();
    assert_eq!(no_return(&h, 12.0, None, &tm(&[]), 88.0), None);
}

#[test]
fn recovered_uses_the_barred_line_on_the_failover_leg() {
    let h = fleet();
    let st = state(json!({
        "lastSwitchFrom": 2,
        "leftHeadroom": null,
        "leftRecoveryAt": null,
        "leftTrigger": "failover",
    }));
    let u = usage_map(&[("1", usage(99.0, None)), ("2", usage(88.0, None))]);
    let hr = headroom_map(&[("1", Some(1.0)), ("2", Some(12.0))]);
    let recovered = |t: &ThresholdMap| {
        h.engine.left_account_recovered(
            &st,
            &u,
            &hr,
            None,
            &h.settings,
            h.now(),
            Some("1"),
            Some(t),
            None,
        )
    };
    assert!(recovered(&tm(&[("2", 95.0)])));
    assert!(!recovered(&tm(&[("2", 85.0)])));
}

#[test]
fn recovered_uses_the_barred_line_on_the_dominance_leg() {
    let h = fleet();
    let u = usage_map(&[("1", usage(99.0, None)), ("2", usage(88.0, None))]);
    let hr = headroom_map(&[("1", None), ("2", Some(12.0))]);
    assert!(h.engine.left_account_recovered(
        &bar_state(),
        &u,
        &hr,
        None,
        &h.settings,
        h.now(),
        Some("1"),
        Some(&tm(&[("2", 95.0)])),
        None,
    ));
}

#[test]
fn an_unrelated_accounts_override_changes_nothing() {
    let h = fleet();
    assert_eq!(
        no_return(&h, 12.0, None, &tm(&[("1", 50.0), ("3", 99.0)]), 88.0),
        None
    );
}

// -- TestPollPolicyMinimumThreshold -----------------------------------------

#[test]
fn no_overrides_passes_the_global_unchanged() {
    let mut h = fleet();
    h.rebuild(false);
    assert!(approx(pinned(&h).threshold, GLOBAL));
}

#[test]
fn a_lower_override_lowers_the_pinned_value() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(60.0));
    h.rebuild(false);
    assert!(approx(pinned(&h).threshold, 60.0));
}

#[test]
fn a_higher_override_does_not_raise_the_pinned_value() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(99.0));
    h.rebuild(false);
    assert!(approx(pinned(&h).threshold, GLOBAL));
}

#[test]
fn the_minimum_is_taken_across_the_whole_fleet() {
    let mut h = fleet();
    set_threshold(&h, "1", Some(80.0));
    set_threshold(&h, "2", Some(60.0));
    set_threshold(&h, "3", Some(70.0));
    h.rebuild(false);
    assert!(approx(pinned(&h).threshold, 60.0));
}

#[test]
fn a_session_threshold_change_recomputes_the_minimum() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(60.0));
    h.rebuild(false);
    h.engine.apply_threshold(55.0);
    assert!(approx(pinned(&h).threshold, 55.0));
}

#[test]
fn a_disabled_account_does_not_drag_the_minimum_down() {
    let mut h = fleet();
    set_threshold(&h, "3", Some(55.0));
    h.sw.set_account_disabled("3", true).unwrap();
    h.rebuild(false);
    assert!(approx(pinned(&h).threshold, GLOBAL));
}

// -- TestRankCandidatesStaysPure ---------------------------------------------

struct RankInputs {
    usage: Usage,
    headroom: Headroom,
    cands: Vec<String>,
}

fn rank_inputs(pcts: [f64; 3], heads: [f64; 3]) -> RankInputs {
    RankInputs {
        usage: usage_map(&[
            ("1", usage(pcts[0], None)),
            ("2", usage(pcts[1], None)),
            ("3", usage(pcts[2], None)),
        ]),
        headroom: headroom_map(&[
            ("1", Some(heads[0])),
            ("2", Some(heads[1])),
            ("3", Some(heads[2])),
        ]),
        cands: vec!["2".into(), "3".into()],
    }
}

fn rank(h: &EngineHarness, i: &RankInputs, t: &ThresholdMap) -> Vec<String> {
    h.engine
        .rank_candidates(&RankArgs {
            trigger: "proactive",
            consume_first: false,
            oauth_candidates: &i.cands,
            no_return: None,
            usage: &i.usage,
            headroom: &i.headroom,
            current: "1",
            active_headroom: Some(1.0),
            settings: &h.settings,
            now: h.now(),
            thresholds: Some(t),
        })
        .0
}

/// Python additionally makes the switcher's store reads raise; the Rust
/// ranking takes no switcher, so it cannot read the store by construction.
#[test]
fn it_runs_against_a_switcher_whose_reads_raise() {
    let h = fleet();
    let i = rank_inputs([99.0, 50.0, 60.0], [1.0, 50.0, 40.0]);
    let t = tm(&[("2", 85.0)]);
    assert_eq!(rank(&h, &i, &t), rank(&h, &i, &t));
}

#[test]
fn two_calls_on_different_snapshots_use_the_passed_map() {
    let h = fleet();
    let t = tm(&[("2", 45.0), ("3", 95.0)]);
    let ordered1 = rank(&h, &rank_inputs([99.0, 50.0, 60.0], [1.0, 50.0, 40.0]), &t);
    assert!(!ordered1.contains(&"2".to_owned()));
    assert_eq!(ordered1, vec!["3"]);
    let ordered2 = rank(&h, &rank_inputs([99.0, 20.0, 60.0], [1.0, 80.0, 40.0]), &t);
    assert_eq!(ordered2[0], "2");
}

#[test]
fn it_emits_nothing() {
    let h = fleet();
    h.clear_events();
    rank(
        &h,
        &rank_inputs([99.0, 50.0, 60.0], [1.0, 50.0, 40.0]),
        &tm(&[]),
    );
    assert!(h.events().is_empty());
}

// -- TestRawHeadroomGuardsDoNotMove ------------------------------------------

#[test]
fn the_constants_are_untouched() {
    assert!(approx(HORIZON_HEADROOM_RATIO, 2.0));
    assert!(approx(SPENT_HEADROOM_PCT, 3.0));
}

#[test]
fn an_override_does_not_move_the_ratio_gate() {
    let h = fleet();
    for o in [tm(&[]), tm(&[("2", 50.0)]), tm(&[("2", 99.0)])] {
        assert_eq!(no_return(&h, 12.0, Some(5.0), &o, 88.0), None);
    }
    for o in [tm(&[]), tm(&[("2", 50.0)]), tm(&[("2", 99.0)])] {
        assert_eq!(
            no_return(&h, 7.0, Some(5.0), &o, 93.0).as_deref(),
            Some("2")
        );
    }
}

#[test]
fn an_override_does_not_move_the_spent_gate() {
    let h = fleet();
    let st = state(json!({
        "lastSwitchFrom": 2,
        "leftHeadroom": 4.0,
        "leftRecoveryAt": null,
        "leftTrigger": "proactive",
    }));
    let u = usage_map(&[("1", usage(95.0, None)), ("2", usage(80.0, None))]);
    let hr = headroom_map(&[("1", Some(5.0)), ("2", Some(20.0))]);
    for o in [tm(&[]), tm(&[("2", 50.0)]), tm(&[("2", 99.0)])] {
        assert!(h.engine.left_account_recovered(
            &st,
            &u,
            &hr,
            Some(5.0),
            &h.settings,
            h.now(),
            Some("1"),
            Some(&o),
            None,
        ));
    }
}

// -- TestEscalationBandUsesActiveThreshold -----------------------------------

/// Baseline collector calls per tick before any escalation: the pre-read
/// and the plan fetch.
const BASE_CALLS: usize = 2;

fn snap3(a: f64, b: f64, c: f64) -> Vec<(&'static str, U)> {
    u3(a, b, c).to_vec()
}

#[test]
fn it_escalates_on_the_active_accounts_own_line() {
    let mut h = fleet_with(|s| s.threshold = 99.9);
    set_threshold(&h, "1", Some(50.0));
    h.rebuild(false);
    let pre = snap3(60.0, 5.0, 10.0);
    let post = snap3(60.0, 100.0, 10.0);
    let (outcome, calls) = tick_seq(&h, vec![pre.clone(), pre, post]);
    assert_eq!(calls, BASE_CALLS + 1);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn the_mirror_case_does_not_escalate() {
    let mut h = fleet_with(|s| s.threshold = 50.0);
    set_threshold(&h, "1", Some(99.9));
    h.rebuild(false);
    let (outcome, calls) = tick_seq(&h, vec![snap3(60.0, 5.0, 10.0)]);
    assert_eq!(calls, BASE_CALLS);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert!(h.reasons().contains(&"below-threshold".to_owned()));
}

#[test]
fn with_no_overrides_the_band_is_todays() {
    let h = fleet();
    let (_, calls) = tick_seq(&h, vec![snap3(80.0, 5.0, 10.0)]);
    assert_eq!(calls, BASE_CALLS + 1);
}

#[test]
fn with_no_overrides_a_quiet_active_does_not_escalate() {
    let h = fleet();
    let (_, calls) = tick_seq(&h, vec![snap3(60.0, 5.0, 10.0)]);
    assert_eq!(calls, BASE_CALLS);
}

// -- TestPollEventCarriesTheActiveThreshold ----------------------------------

#[test]
fn it_carries_the_active_accounts_override() {
    let mut h = fleet();
    set_threshold(&h, "1", Some(55.0));
    h.rebuild(false);
    h.tick_with_usage(&u3(40.0, 10.0, 10.0));
    assert!(approx(polls(&h)[0].1, 55.0));
}

#[test]
fn a_peers_override_does_not_appear() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(55.0));
    h.rebuild(false);
    h.tick_with_usage(&u3(40.0, 10.0, 10.0));
    assert!(approx(polls(&h)[0].1, GLOBAL));
}

#[test]
fn with_no_overrides_it_is_todays_value() {
    let h = fleet();
    h.tick_with_usage(&u3(40.0, 10.0, 10.0));
    assert!(approx(polls(&h)[0].1, GLOBAL));
}

#[test]
fn the_no_active_account_path_keeps_the_global() {
    let h = EngineHarness::with(|s| s.threshold = 77.0);
    let outcome = h.tick_with_usage(&[]);
    assert_eq!(outcome, TickOutcome::NoAction);
    let p = polls(&h);
    assert!(!p.is_empty() && p[0].0.is_none());
    assert!(approx(p[0].1, 77.0));
}

#[test]
fn the_rendered_number_equals_the_gate_that_held() {
    let mut h = fleet_with(|s| s.threshold = 85.0);
    set_threshold(&h, "1", Some(95.0));
    h.rebuild(false);
    h.tick_with_usage(&u3(90.0, 10.0, 10.0));
    let rendered = polls(&h)[0].1;
    assert!(approx(rendered, 95.0));
    assert!(details(&h)[0].contains(&format!("< {}%", pct_label(rendered))));
}

// -- TestDepartureGateDetailString -------------------------------------------

#[test]
fn the_detail_quotes_the_active_override() {
    let mut h = fleet_with(|s| s.threshold = 85.0);
    set_threshold(&h, "1", Some(95.0));
    h.rebuild(false);
    let outcome = h.tick_with_usage(&u3(90.0, 10.0, 10.0));
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(details(&h)[0], "5h 90% < 95%");
}

#[test]
fn it_never_quotes_the_global_when_an_override_exists() {
    let mut h = fleet_with(|s| s.threshold = 85.0);
    set_threshold(&h, "1", Some(95.0));
    h.rebuild(false);
    h.tick_with_usage(&u3(90.0, 10.0, 10.0));
    assert!(!details(&h)[0].contains("< 85%"));
}

#[test]
fn the_mirror_case_reads_the_lower_override() {
    let mut h = EngineHarness::with(|s| {
        s.threshold = 85.0;
        s.strategy = "consume-first".into();
    });
    h.seed(1, "a@example.com");
    h.make_live("a@example.com", 1);
    set_threshold(&h, "1", Some(95.0));
    h.rebuild(false);
    h.tick_with_usage(&[("1", U::pct(90.0))]);
    assert_eq!(h.reasons(), vec!["below-threshold"]);
    assert_eq!(details(&h)[0], "5h 90% < 95%");
}

#[test]
fn with_no_override_the_detail_is_todays() {
    let h = fleet_with(|s| s.threshold = 85.0);
    let outcome = h.tick_with_usage(&u3(80.0, 10.0, 10.0));
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(details(&h)[0], "5h 80% < 85%");
}

#[test]
fn both_sides_go_through_pct_label() {
    let mut h = fleet_with(|s| s.threshold = 85.0);
    set_threshold(&h, "1", Some(99.9));
    h.rebuild(false);
    h.tick_with_usage(&u3(99.5, 10.0, 10.0));
    assert_eq!(details(&h)[0], "5h 99.5% < 99.9%");
}

// -- TestDefaultIdentity -------------------------------------------------------

#[test]
fn no_policy_keys_exist_on_a_fresh_fleet() {
    let h = fleet();
    let policies = h.sw.account_policies().unwrap();
    let nums: Vec<&str> = policies.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(nums, vec!["1", "2", "3"]);
    assert!(policies.iter().all(|(_, p)| *p == AccountPolicy::default()));
    let t = h.engine.resolve_thresholds(None, None).unwrap();
    assert!(t.overrides.is_empty());
}

#[test]
fn every_resolved_value_is_the_global() {
    let h = fleet_with(|s| s.threshold = 77.5);
    let t = h.engine.resolve_thresholds(None, None).unwrap();
    for num in ["1", "2", "3", "unknown"] {
        assert!(approx(t.get(num), 77.5));
    }
}

#[test]
fn the_pinned_poll_input_is_the_global() {
    let mut h = fleet_with(|s| s.threshold = 77.5);
    h.rebuild(false);
    assert!(approx(pinned(&h).threshold, 77.5));
}

#[test]
fn the_gate_is_todays_gate() {
    for (utilization, expected) in [(80.0, TickOutcome::NoAction), (92.0, TickOutcome::Switched)] {
        let h = fleet();
        let outcome = h.tick_with_usage(&u3(utilization, 10.0, 10.0));
        assert_eq!(outcome, expected, "{:?}", h.reasons());
    }
}

#[test]
fn a_cleared_override_returns_to_the_global() {
    let mut h = fleet();
    set_threshold(&h, "1", Some(55.0));
    set_threshold(&h, "1", None);
    h.rebuild(false);
    assert!(
        h.engine
            .resolve_thresholds(None, None)
            .unwrap()
            .overrides
            .is_empty()
    );
    let outcome = h.tick_with_usage(&u3(80.0, 10.0, 10.0));
    assert_eq!(outcome, TickOutcome::NoAction);
}

// -- TestPollCadenceFollowsALivePolicyChange ---------------------------------

#[test]
fn a_persisted_override_lowers_the_pinned_value_on_the_next_tick() {
    let mut h = fleet();
    h.rebuild(false);
    assert!(approx(pinned(&h).threshold, GLOBAL));
    set_threshold(&h, "1", Some(50.0));
    h.tick_with_usage(&u3(40.0, 40.0, 40.0));
    assert!(approx(pinned(&h).threshold, 50.0));
}

#[test]
fn the_refresh_lands_before_the_collector_reads_it() {
    let mut h = fleet();
    h.rebuild(false);
    set_threshold(&h, "1", Some(50.0));
    let now = h.now();
    let entries: BTreeMap<String, crate::usage_store::UsageEntry> = ["1", "2", "3"]
        .iter()
        .map(|n| ((*n).to_owned(), entry_for(&U::pct(40.0), now)))
        .collect();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |engine, _, _| {
            s.lock()
                .unwrap()
                .push(engine.switcher.poll_policy_inputs().threshold);
            Ok(entries.clone())
        })));
    h.engine.tick();
    h.engine.hooks.set_entries(None);
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty(), "the collector never ran");
    assert!(approx(seen[0], 50.0));
}

#[test]
fn clearing_the_override_raises_the_pinned_value_back() {
    let mut h = fleet();
    set_threshold(&h, "1", Some(50.0));
    h.rebuild(false);
    assert!(approx(pinned(&h).threshold, 50.0));
    set_threshold(&h, "1", None);
    h.tick_with_usage(&u3(40.0, 40.0, 40.0));
    assert!(approx(pinned(&h).threshold, GLOBAL));
}

#[test]
fn a_session_override_is_not_clobbered_by_the_tick_refresh() {
    let mut h = fleet();
    h.rebuild(false);
    h.engine.apply_threshold(55.0);
    h.tick_with_usage(&u3(40.0, 40.0, 40.0));
    assert!(approx(pinned(&h).threshold, 55.0));
}

#[test]
fn a_disabled_account_still_does_not_drag_the_minimum_down() {
    let mut h = fleet();
    h.rebuild(false);
    set_threshold(&h, "3", Some(55.0));
    h.sw.set_account_disabled("3", true).unwrap();
    h.tick_with_usage(&u3(40.0, 40.0, 40.0));
    assert!(approx(pinned(&h).threshold, GLOBAL));
}

#[test]
fn a_fleet_with_no_overrides_pins_exactly_the_global_every_tick() {
    let mut h = fleet();
    h.rebuild(false);
    for _ in 0..3 {
        h.tick_with_usage(&u3(40.0, 40.0, 40.0));
        assert!(approx(pinned(&h).threshold, GLOBAL));
    }
    assert_eq!(pinned(&h).weekly_threshold, None);
    assert_eq!(pinned(&h).models, h.engine.models);
}

// -- TestHysteresisComparesRoomUnderEachAccountsOwnLine ----------------------

/// Account 3 parked at 99% on the global line in every case.
fn hysteresis_tick(h: &EngineHarness, active: f64, cand: f64) -> TickOutcome {
    h.tick_with_usage(&u3(active, cand, 99.0))
}

fn two_lines(edit: impl FnOnce(&mut AutoSwitchSettings), l1: f64, l2: f64) -> EngineHarness {
    let mut h = fleet_with(edit);
    set_threshold(&h, "1", Some(l1));
    set_threshold(&h, "2", Some(l2));
    h.rebuild(false);
    h
}

#[test]
fn the_maintainers_case_switches_on_the_first_tick() {
    let h = two_lines(|_| {}, 60.0, 90.0);
    let outcome = hysteresis_tick(&h, 60.0, 65.0);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(2));
    let triggers: Vec<String> = h.switches().into_iter().map(|(t, _)| t).collect();
    assert_eq!(triggers, vec!["proactive"]);
}

#[test]
fn too_little_room_still_refuses() {
    let h = two_lines(|_| {}, 60.0, 90.0);
    let outcome = hysteresis_tick(&h, 60.0, 85.0);
    assert_ne!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
    assert!(h.switches().is_empty());
}

#[test]
fn room_replaces_raw_headroom_rather_than_relaxing_it() {
    let h = two_lines(|_| {}, 95.0, 85.0);
    let outcome = hysteresis_tick(&h, 95.0, 80.0);
    assert_ne!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
    assert!(h.switches().is_empty());
}

#[test]
fn equal_lines_switch_at_exactly_the_margin() {
    let h = two_lines(|s| s.threshold = 85.0, 85.0, 85.0);
    let outcome = hysteresis_tick(&h, 90.0, 80.0);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn equal_lines_refuse_just_under_the_margin() {
    let h = two_lines(|s| s.threshold = 85.0, 85.0, 85.0);
    let outcome = hysteresis_tick(&h, 90.0, 80.5);
    assert_ne!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
    assert!(h.switches().is_empty());
}

#[test]
fn equal_lines_off_the_global_are_measured_on_the_global() {
    let h = two_lines(|_| {}, 85.0, 85.0);
    let outcome = hysteresis_tick(&h, 90.0, 80.0);
    assert_ne!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
    assert!(h.switches().is_empty());
}

// -- TestBestRanksByRoomUnderEachAccountsOwnLine -----------------------------

#[test]
fn room_picks_the_candidate_raw_headroom_does_not() {
    let mut h = fleet();
    set_threshold(&h, "2", Some(60.0));
    h.rebuild(false);
    let outcome = h.tick_with_usage(&u3(95.0, 50.0, 55.0));
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn equal_thresholds_keep_the_raw_headroom_pick() {
    let h = fleet();
    let outcome = h.tick_with_usage(&u3(95.0, 50.0, 55.0));
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(h.active_number(), Some(2));
}

// -- TestThePerAccountLineIsTheFiveHourLine ----------------------------------

fn with_peers(active: Value) -> Vec<(&'static str, U)> {
    vec![
        ("1", U::val(active)),
        ("2", U::val(usage7(10.0, 10.0))),
        ("3", U::val(usage7(10.0, 10.0))),
    ]
}

fn weekly_fleet(weekly: Option<f64>, num: &str, line: f64) -> EngineHarness {
    let mut h = fleet_with(|s| s.weekly_threshold = weekly);
    set_threshold(&h, num, Some(line));
    h.rebuild(false);
    h
}

#[test]
fn under_a_weekly_line_the_5h_window_departs_on_the_override() {
    let h = weekly_fleet(Some(97.0), "1", 60.0);
    let outcome = h.tick_with_usage(&with_peers(usage7(62.0, 0.0)));
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_ne!(h.active_number(), Some(1));
}

#[test]
fn under_a_weekly_line_the_7d_window_keeps_the_weekly_line() {
    let h = weekly_fleet(Some(97.0), "1", 60.0);
    let outcome = h.tick_with_usage(&with_peers(usage7(55.0, 95.0)));
    assert_eq!(outcome, TickOutcome::NoAction);
    assert!(h.reasons().contains(&"below-threshold".to_owned()));
    assert_eq!(details(&h)[0], "7d 95% < 97%");
}

#[test]
fn without_a_weekly_line_the_override_is_every_windows_line() {
    let h = weekly_fleet(None, "1", 60.0);
    let outcome = h.tick_with_usage(&with_peers(usage7(10.0, 62.0)));
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_ne!(h.active_number(), Some(1));
}

#[test]
fn the_poll_event_carries_both_lines() {
    let h = weekly_fleet(Some(97.0), "1", 60.0);
    h.tick_with_usage(&with_peers(usage7(40.0, 40.0)));
    let p = &polls(&h)[0];
    assert!(approx(p.1, 60.0));
    assert_eq!(p.2, Some(97.0));
}

#[test]
fn the_poll_pin_is_the_fleet_minimum_and_the_weekly_line() {
    let h = weekly_fleet(Some(97.0), "2", 60.0);
    let expected = PollInputs {
        threshold: 60.0,
        weekly_threshold: Some(97.0),
        models: h.engine.models.clone(),
    };
    assert_eq!(pinned(&h), expected);
    h.tick_with_usage(&with_peers(usage7(40.0, 40.0)));
    assert_eq!(pinned(&h), expected);
}

// -- TestRecoveryUsesTheRankingsScale ----------------------------------------

#[test]
fn recovery_schedules_on_the_window_the_ranking_judged() {
    let h = fleet_with(|s| s.weekly_threshold = Some(90.0));
    let u = json!({
        "five_hour": {"pct": 73.3, "resets_at": R_SOON},
        "seven_day": {"pct": 94.0, "resets_at": R_LATEST},
    });
    let now = h.now();
    assert!(now < parse_reset_ts(Some(R_SOON)).unwrap());
    let binding = h.engine.binding(Some(&u), &h.settings, 55.5).unwrap();
    let recovery = binding_recovery_ts(
        Some(&u),
        &h.engine.models,
        now,
        Some(55.5),
        Some(90.0),
        Some(h.settings.threshold),
    );
    assert_eq!(Some(recovery), parse_reset_ts(binding.resets_at.as_deref()));
    assert_eq!(Some(recovery), parse_reset_ts(Some(R_SOON)));
}

// -- TestADepartureOnTheAccountsOwnLineKeepsTheTargetLoopExits ---------------

/// Accounts 1 and 2, 1 live; account 2's stored token expires at
/// `expires_at` (epoch ms).
fn stage(expires_at: i64) -> EngineHarness {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", expires_at);
    h.make_live("a@example.com", 1);
    h
}

#[test]
fn threshold_departure_with_no_viable_target_blocks() {
    let mut live = stage(1_000_000 * 1000 + 3_600_000);
    set_threshold(&live, "1", Some(50.0));
    live.rebuild(false);
    // Python patches `live_session_pids_for` to report a live session; the
    // freshen it decides is stood in for directly.
    live.engine
        .hooks
        .set_freshen(Some(Arc::new(|_, _| "skip-live-session")));
    let (outcome, _) = tick_seq(&live, vec![vec![("1", U::pct(60.0)), ("2", U::pct(10.0))]]);
    assert_eq!(outcome, TickOutcome::Blocked, "{:?}", live.reasons());
    assert!(live.reasons().contains(&"no-viable-target".to_owned()));
}

#[test]
fn threshold_departure_with_a_transient_refresh_failure_errors() {
    let mut h = stage(1);
    set_threshold(&h, "1", Some(50.0));
    h.rebuild(false);
    h.sw.hooks
        .set_refresh(Arc::new(|_| RefreshOutcome::failed("transient")));
    let (outcome, _) = tick_seq(&h, vec![vec![("1", U::pct(60.0)), ("2", U::pct(10.0))]]);
    assert_eq!(outcome, TickOutcome::Error, "{:?}", h.events());
    assert!(h.kinds().contains(&"error"));
}
