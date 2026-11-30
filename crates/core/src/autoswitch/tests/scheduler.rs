//! `TestAdaptiveScheduler` (tests/test_autoswitch.py): end-to-end through the
//! real store. O(1) baseline, escalations, skip-to-reset, movement-based
//! cadence, and the 429-blind active account.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::autoswitch::testkit::{EngineHarness, iso_at, usage};
use crate::autoswitch::{EventKind, NO_RESET_FALLBACK_S, TickOutcome};
use crate::oauth::{RefreshOutcome, UsageOutcome};
use crate::poll_policy::{
    CANDIDATE_DEFAULT_INTERVAL_S, EXHAUSTED_INTERVAL_S, JITTER_FRAC, RESET_SLACK_S,
};
use crate::pyjson;
use crate::settings::AutoSwitchSettings;
use crate::usage_store::{
    FetchRecord, Identities, RETRY_AFTER_FLOOR_CAP_S, RETRY_AFTER_MARGIN_S, TRUST_MAX_AGE_S,
    UsageEntry, failure_backoff_s,
};

const EMAILS: [&str; 3] = ["a@example.com", "b@example.com", "c@example.com"];

const R_SOON: &str = "2024-01-05T00:00:00Z";
const R_LATER: &str = "2024-01-08T00:00:00Z";
const R_LATEST: &str = "2024-01-10T00:00:00Z";

/// `_usage7(pct5, pct7, reset7)`.
fn usage7(pct5: f64, pct7: f64, reset7: &str) -> Value {
    json!({"five_hour": {"pct": pct5}, "seven_day": {"pct": pct7, "resets_at": reset7}})
}

fn email(num: &str) -> &'static str {
    EMAILS[num.parse::<usize>().unwrap() - 1]
}

fn ids(num: &str) -> Identities {
    BTreeMap::from([(num.to_owned(), (email(num).to_owned(), String::new()))])
}

/// The scripted network: what each account's usage request answers, and how
/// often each was asked (Python's `_counting_fetch`).
#[derive(Clone, Default)]
struct Net {
    counts: Arc<Mutex<BTreeMap<String, i64>>>,
    usage: Arc<Mutex<BTreeMap<String, Value>>>,
    errors: Arc<Mutex<BTreeMap<String, String>>>,
}

impl Net {
    fn install(h: &EngineHarness) -> Net {
        let net = Net::default();
        let n = net.clone();
        h.on_usage(move |_, call| {
            let num = call.account_num.to_owned();
            *n.counts.lock().unwrap().entry(num.clone()).or_insert(0) += 1;
            if let Some(err) = n.errors.lock().unwrap().get(&num) {
                return UsageOutcome {
                    error: Some(err.clone()),
                    ..Default::default()
                };
            }
            UsageOutcome {
                usage: n.usage.lock().unwrap().get(&num).cloned(),
                ..Default::default()
            }
        });
        net
    }

    fn counts(&self) -> BTreeMap<String, i64> {
        self.counts.lock().unwrap().clone()
    }

    fn count(&self, num: &str) -> i64 {
        self.counts().get(num).copied().unwrap_or(0)
    }

    fn clear(&self) {
        self.counts.lock().unwrap().clear();
    }
}

fn counts(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs.iter().map(|(n, c)| ((*n).to_owned(), *c)).collect()
}

/// `_harness(temp_home, monkeypatch, accounts, **settings)`.
fn harness_with(
    accounts: usize,
    edit: impl FnOnce(&mut AutoSwitchSettings),
) -> (EngineHarness, Net) {
    let h = EngineHarness::with(edit);
    for (i, email) in EMAILS.iter().take(accounts).enumerate() {
        h.seed(i as i64 + 1, email);
    }
    h.make_live("a@example.com", 1);
    let net = Net::install(&h);
    (h, net)
}

fn harness(accounts: usize) -> (EngineHarness, Net) {
    harness_with(accounts, |_| {})
}

/// `_tick(h, counts, usage_by_num, errors_by_num)`.
fn tick(
    h: &EngineHarness,
    net: &Net,
    usage: &[(&str, Value)],
    errors: &[(&str, &str)],
) -> TickOutcome {
    *net.usage.lock().unwrap() = usage
        .iter()
        .map(|(n, v)| ((*n).to_owned(), v.clone()))
        .collect();
    *net.errors.lock().unwrap() = errors
        .iter()
        .map(|(n, e)| ((*n).to_owned(), (*e).to_owned()))
        .collect();
    h.engine.tick()
}

fn u(pct: f64) -> Value {
    usage(pct, None)
}

/// Record a usage 429 for one account, as a refused refresh does.
fn refuse(h: &EngineHarness, num: &str, retry_after_s: f64) {
    h.sw.usage_store
        .record(
            &BTreeMap::from([(
                num.to_owned(),
                FetchRecord::failure("http-429", Some(retry_after_s)),
            )]),
            &ids(num),
            None,
            None,
        )
        .unwrap();
}

fn entry(h: &EngineHarness, num: &str) -> UsageEntry {
    h.sw.usage_store.entries::<&str>(&ids(num), &[])[num].clone()
}

/// `(from, to, trigger)` of every switch event.
fn switches(h: &EngineHarness) -> Vec<(i64, i64, String)> {
    h.events()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Switch {
                trigger, from, to, ..
            } => Some((
                from.as_ref().unwrap()["number"].as_i64().unwrap(),
                to.as_ref().unwrap()["number"].as_i64().unwrap(),
                trigger.clone(),
            )),
            _ => None,
        })
        .collect()
}

/// The no-switch details, in order.
fn details(h: &EngineHarness) -> Vec<String> {
    h.events()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::NoSwitch { detail, .. } => Some(detail.clone()),
            _ => None,
        })
        .collect()
}

fn unhealthy(h: &EngineHarness) -> i64 {
    h.engine.runtime().unhealthy_ticks
}

/// Set the fake clock to an absolute epoch (Python's `h.clock.now = t`).
fn set_now(h: &EngineHarness, t: f64) {
    let now = h.now();
    assert!(t >= now, "the clock only moves forward");
    h.advance(t - now);
}

/// Spy on the engine's usage collections, recording every `fetch` set.
fn spy_fetches(h: &EngineHarness, only_nonempty: bool) -> Arc<Mutex<Vec<BTreeSet<String>>>> {
    let sets = Arc::new(Mutex::new(Vec::new()));
    let seen = sets.clone();
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |engine, fetch, scheduled| {
            let set = fetch.cloned().unwrap_or_default();
            if !only_nonempty || !set.is_empty() {
                seen.lock().unwrap().push(set);
            }
            engine.switcher.usage_entries_by_account(fetch, scheduled)
        })));
    sets
}

fn set_of(nums: &[&str]) -> BTreeSet<String> {
    nums.iter().map(|n| (*n).to_owned()).collect()
}

#[test]
fn baseline_fetches_active_plus_one_candidate() {
    let (h, net) = harness(3);
    let usage = [("1", u(50.0)), ("2", u(10.0)), ("3", u(20.0))];
    // t0: active (never fetched) + the stalest candidate.
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1)]));
    // t60: active planned MIN_INTERVAL_S out; the never-fetched candidate is due.
    h.advance(60.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1), ("3", 1)]));
    // t120: nobody due.
    h.advance(60.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1), ("3", 1)]));
    // t180: the active account's plan comes due.
    h.advance(60.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.counts(), counts(&[("1", 2), ("2", 1), ("3", 1)]));
}

#[test]
fn near_threshold_escalates_to_full_refresh() {
    // threshold 90, margin 15: active at 80% is within the escalation band.
    let (h, net) = harness(3);
    let outcome = tick(
        &h,
        &net,
        &[("1", u(80.0)), ("2", u(10.0)), ("3", u(20.0))],
        &[],
    );
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1), ("3", 1)]));
}

#[test]
fn active_unknown_escalates_before_failover() {
    let (h, net) = harness_with(3, |s| s.unhealthy_ticks = 1);
    let outcome = tick(
        &h,
        &net,
        &[("2", u(10.0)), ("3", u(50.0))],
        &[("1", "timeout")],
    );
    // Candidate data was refreshed in the same tick the failover ran on.
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1), ("3", 1)]));
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn active_cadence_floor_and_decay() {
    // MIN_INTERVAL_S first; unmoved usage decays the interval x1.5.
    let (h, net) = harness(2);
    let usage = [("1", u(10.0)), ("2", u(20.0))];
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 1);
    for _ in 0..2 {
        h.advance(60.0);
        tick(&h, &net, &usage, &[]);
    }
    assert_eq!(net.count("1"), 1);
    h.advance(60.0); // age 180s: due again
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 2);
    // Unmoved: interval decayed to 270s, not due at +240, due at +300.
    h.advance(240.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 2);
    h.advance(60.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 3);
}

#[test]
fn urgent_cadence_when_burning_near_the_band() {
    let (h, net) = harness(2);
    tick(&h, &net, &[("1", u(70.0)), ("2", u(10.0))], &[]);
    h.advance(180.0);
    tick(&h, &net, &[("1", u(80.0)), ("2", u(10.0))], &[]); // movement + in band
    assert_eq!(net.count("1"), 2);
    h.advance(60.0);
    tick(&h, &net, &[("1", u(84.0)), ("2", u(10.0))], &[]); // urgent: due after 60s
    assert_eq!(net.count("1"), 3);
}

#[test]
fn in_band_without_movement_keeps_the_floor() {
    let (h, net) = harness(2);
    let usage = [("1", u(80.0)), ("2", u(10.0))];
    tick(&h, &net, &usage, &[]);
    for _ in 0..2 {
        h.advance(60.0);
        tick(&h, &net, &usage, &[]);
    }
    assert_eq!(net.count("1"), 1);
    h.advance(60.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 2);
}

#[test]
fn urgent_band_follows_the_threshold() {
    // threshold 50 (band edge 35): movement at 40% engages the urgent cadence.
    let (h, net) = harness_with(2, |s| s.threshold = 50.0);
    tick(&h, &net, &[("1", u(30.0)), ("2", u(10.0))], &[]);
    h.advance(180.0);
    tick(&h, &net, &[("1", u(40.0)), ("2", u(10.0))], &[]);
    assert_eq!(net.count("1"), 2);
    h.advance(60.0);
    tick(&h, &net, &[("1", u(44.0)), ("2", u(10.0))], &[]);
    assert_eq!(net.count("1"), 3);
}

#[test]
fn stale_candidate_plan_never_gates_the_active() {
    // A plan written while the active slot was an idle candidate (600s out)
    // is overridden past ACTIVE_MAX_INTERVAL_S.
    let (h, net) = harness(2);
    let usage = [("1", u(50.0)), ("2", u(20.0))];
    tick(&h, &net, &usage, &[]);
    h.sw.usage_store
        .set_poll_plan(
            &BTreeMap::from([("1".to_owned(), (Some(h.now() + 600.0), Some(600.0)))]),
            &ids("1"),
        )
        .unwrap();
    h.advance(240.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 1);
    h.advance(120.0); // age 360 >= ACTIVE_MAX_INTERVAL_S
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 2);
}

#[test]
fn exhausted_active_is_rechecked_before_its_reset() {
    let (h, net) = harness(1);
    let usage = [("1", usage(100.0, Some(&iso_at(h.now() + 7200.0))))];
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 1);
    for _ in 0..3 {
        h.advance(400.0);
        tick(&h, &net, &usage, &[]);
    }
    assert_eq!(net.count("1"), 2);
}

#[test]
fn engine_repairs_legacy_reset_parked_active_plan() {
    let (h, net) = harness(1);
    let reset_ts = h.now() + 86_400.0;
    let usage = [("1", usage(100.0, Some(&iso_at(reset_ts))))];
    tick(&h, &net, &usage, &[]);
    h.sw.usage_store
        .set_poll_plan(
            &BTreeMap::from([("1".to_owned(), (Some(reset_ts), Some(300.0)))]),
            &ids("1"),
        )
        .unwrap();
    h.advance(400.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(net.count("1"), 2);
    let e = entry(&h, "1");
    assert!(e.next_poll_at.unwrap() < reset_ts);
}

#[test]
fn band_jump_is_seen_at_most_one_poll_late() {
    let (h, net) = harness(2);
    tick(&h, &net, &[("1", u(40.0)), ("2", u(20.0))], &[]);
    let usage = [("1", u(80.0)), ("2", u(20.0))];
    h.advance(60.0);
    tick(&h, &net, &usage, &[]); // plan-skipped: still believed at 40%
    assert_eq!(net.count("1"), 1);
    h.advance(120.0);
    tick(&h, &net, &usage, &[]); // planned poll sees 80%: escalate-all
    assert_eq!(net.count("1"), 2);
    assert_eq!(net.count("2"), 1); // at the TTL edge: still served
    h.advance(60.0);
    tick(&h, &net, &usage, &[]); // movement in band: urgent cadence
    assert_eq!(net.count("1"), 3);
    assert_eq!(net.count("2"), 2); // now stale: the escalation refreshes it
}

/// `test_a_blind_active_counts_without_refetching_its_peers[shape]`.
fn blind_active_counts(lapsed: bool, pct: f64, known: &str) {
    // The active's refreshes are refused (429) and its last reading aged past
    // STALE_OK_S: a lower bound, which cannot say it is still below its line
    // (#208). The tick counts toward leaving; peers keep their poll plan.
    let (h, net) = harness(3);
    let resets = lapsed.then(|| iso_at(h.now() + 300.0));
    let usage = [
        ("1", usage(pct, resets.as_deref())),
        ("2", u(10.0)),
        ("3", u(20.0)),
    ];
    tick(&h, &net, &usage, &[]);
    h.advance(60.0);
    tick(&h, &net, &usage, &[]);
    refuse(&h, "1", 600.0);
    h.advance(400.0);
    net.clear();
    h.clear_events();
    let outcome = tick(&h, &net, &usage, &[]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(unhealthy(&h), 1);
    assert_eq!(h.reasons(), vec!["active-usage-stale"]);
    assert_eq!(
        details(&h)[0],
        format!(
            "{known}, usage refresh rate-limited; 1/3 before moving to an account with a recent \
             reading"
        )
    );
    assert!(!net.counts().contains_key("1")); // backoff respected
    assert_eq!(net.counts().values().sum::<i64>(), 1); // baseline slot only
}

#[test]
fn a_blind_active_counts_without_refetching_its_peers_far_from_its_line() {
    blind_active_counts(false, 50.0, "5h 50% read 8m ago");
}

#[test]
fn a_blind_active_counts_without_refetching_its_peers_near_its_line() {
    blind_active_counts(false, 86.0, "5h 86% read 8m ago");
}

#[test]
fn a_blind_active_counts_without_refetching_its_peers_reading_lapsed() {
    blind_active_counts(true, 50.0, "no current reading");
}

#[test]
fn a_429_frozen_active_reading_moves_to_a_measured_account() {
    // #208 as reported: line 85, last reading 58%, then every refresh 429s.
    let (h, net) = harness_with(3, |s| s.threshold = 85.0);
    let usage = [("1", u(58.0)), ("2", u(10.0)), ("3", u(20.0))];
    tick(&h, &net, &usage, &[]);
    h.advance(60.0);
    tick(&h, &net, &usage, &[]);
    h.clear_events();
    let mut outcomes = Vec::new();
    for _ in 0..12 {
        h.advance(60.0);
        outcomes.push(tick(&h, &net, &usage, &[("1", "http-429")]));
        if *outcomes.last().unwrap() == TickOutcome::Switched {
            break;
        }
    }
    let reasons = h.reasons();
    assert_eq!(
        *outcomes.last().unwrap(),
        TickOutcome::Switched,
        "{reasons:?}"
    );
    // Younger than STALE_OK_S it still decides; then two counted ticks, then
    // the move to the account with the most room, read in that same tick.
    assert_eq!(
        reasons[reasons.len() - 2..],
        ["active-usage-stale", "active-usage-stale"]
    );
    assert_eq!(
        reasons.iter().filter(|r| *r == "below-threshold").count(),
        reasons.len() - 2
    );
    assert_eq!(switches(&h), vec![(1, 2, "active-stale".to_owned())]);
}

#[test]
fn two_rate_limited_accounts_do_not_swap() {
    // Neither can be measured, so neither is a reason to leave the other.
    let (h, net) = harness(2);
    let usage = [("1", u(50.0)), ("2", u(10.0))];
    tick(&h, &net, &usage, &[]);
    refuse(&h, "1", 3600.0);
    refuse(&h, "2", 3600.0);
    h.advance(400.0);
    net.clear();
    h.clear_events();
    for _ in 0..9 {
        assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
        h.advance(60.0);
    }
    assert_eq!(switches(&h), vec![]);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(net.counts(), BTreeMap::new());
    let mut expected = vec!["active-usage-stale"; 2];
    expected.extend(vec!["no-verified-target"; 7]);
    assert_eq!(h.reasons(), expected);
}

#[test]
fn a_window_reset_during_the_backoff_still_needs_a_measured_account() {
    // The active's window resets inside the 429's backoff, so its reading
    // reads unknown. The engine still leaves only for a measured account
    // with room, never onto the 98% peer the failover escape would take.
    let (h, net) = harness(2);
    let mut usage = vec![
        ("1", usage(50.0, Some(&iso_at(h.now() + 600.0)))),
        ("2", u(98.0)),
    ];
    tick(&h, &net, &usage, &[]);
    refuse(&h, "1", 3600.0);
    h.advance(700.0);
    h.clear_events();
    for _ in 0..4 {
        assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
        h.advance(60.0);
    }
    let last_poll = h
        .events()
        .into_iter()
        .rev()
        .find_map(|e| match e.kind {
            EventKind::Poll { headroom, .. } => Some(headroom),
            _ => None,
        })
        .unwrap();
    assert_eq!(last_poll["1"], None);
    let mut expected = vec!["active-usage-stale"; 2];
    expected.extend(vec!["no-verified-target"; 2]);
    assert_eq!(h.reasons(), expected);
    assert!(details(&h).last().unwrap().contains("no current reading"));
    assert_eq!(h.active_number(), Some(1));
    // Once the peer has room, the same state moves to it.
    usage[1].1 = u(20.0);
    h.advance(200.0);
    assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::Switched);
    assert_eq!(switches(&h), vec![(1, 2, "active-stale".to_owned())]);
}

#[test]
fn an_active_unreadable_for_another_reason_still_fails_over() {
    // Not a 429: the failover escape keeps its landing rule.
    let (h, net) = harness_with(2, |s| s.unhealthy_ticks = 1);
    let outcome = tick(&h, &net, &[("2", u(98.0))], &[("1", "timeout")]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(switches(&h), vec![(1, 2, "failover".to_owned())]);
}

/// Account 1 goes blind and the engine moves to account 2.
fn leave_blind_for_2(h: &EngineHarness, net: &Net, usage: &[(&str, Value)]) {
    tick(h, net, usage, &[]);
    refuse(h, "1", 3600.0);
    h.advance(400.0);
    let mut outcome = TickOutcome::NoAction;
    for _ in 0..3 {
        outcome = tick(h, net, usage, &[]);
        h.advance(60.0);
    }
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn the_account_left_blind_is_not_returned_to_on_its_old_reading() {
    let (h, net) = harness_with(2, |s| s.cooldown_seconds = 0.0);
    let usage = [("1", u(50.0)), ("2", u(10.0))];
    leave_blind_for_2(&h, &net, &usage);
    // Now account 2 goes blind, while account 1 is still refused.
    refuse(&h, "2", 3600.0);
    h.advance(400.0);
    h.clear_events();
    for _ in 0..6 {
        assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
        h.advance(60.0);
    }
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(h.reasons().last().unwrap(), "no-verified-target");
}

#[test]
fn the_account_left_blind_is_returned_to_once_it_reads_again() {
    let (h, net) = harness(2);
    let usage = [("1", u(50.0)), ("2", u(10.0))];
    leave_blind_for_2(&h, &net, &usage);
    // Account 1's backoff runs out, then account 2 goes blind. Account 1
    // reads 50% again: no better than when it was left, but measured.
    h.advance(4200.0);
    refuse(&h, "2", 3600.0);
    h.advance(400.0);
    h.clear_events();
    let mut outcome = TickOutcome::NoAction;
    for _ in 0..3 {
        outcome = tick(&h, &net, &usage, &[]);
        h.advance(60.0);
    }
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(switches(&h), vec![(2, 1, "active-stale".to_owned())]);
}

#[test]
fn the_move_off_a_blind_active_waits_out_the_cooldown() {
    let (h, net) = harness(2);
    let usage = [("1", u(50.0)), ("2", u(10.0))];
    tick(&h, &net, &usage, &[]);
    refuse(&h, "1", 3600.0);
    h.advance(400.0);
    let now = h.now();
    h.engine
        .mutate_state(|s| {
            s.insert("lastSwitchAt".into(), json!(now));
        })
        .unwrap();
    let before = net.count("2");
    for _ in 0..5 {
        // 0s..240s into the 300s cooldown
        assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
        h.advance(60.0);
    }
    let reasons = h.reasons();
    assert_eq!(
        reasons[reasons.len() - 3..],
        ["cooldown", "cooldown", "cooldown"]
    );
    // Its own poll plan came due once; the landing check does not run while
    // the cooldown holds.
    assert_eq!(net.count("2"), before + 1);
    assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::Switched);
    assert_eq!(switches(&h), vec![(1, 2, "active-stale".to_owned())]);
}

#[test]
fn a_refresh_that_gets_through_clears_the_count() {
    let (h, net) = harness(3);
    let usage = [("1", u(50.0)), ("2", u(10.0)), ("3", u(20.0))];
    tick(&h, &net, &usage, &[]);
    refuse(&h, "1", 600.0);
    h.advance(400.0);
    tick(&h, &net, &usage, &[]);
    h.advance(60.0);
    tick(&h, &net, &usage, &[]);
    assert_eq!(unhealthy(&h), 2);
    h.advance(200.0); // past the 600s backoff
    h.clear_events();
    assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
    assert_eq!(unhealthy(&h), 0);
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

/// `test_a_frozen_reading_at_or_over_its_line_leaves_at_once[pct]`.
fn frozen_reading_over_its_line(pct: f64, trigger: &str) {
    // A lower bound does show a crossing: no waiting out the count, and the
    // peers are refreshed to pick the best landing.
    let (h, net) = harness(3);
    let reading = usage(pct, Some(&iso_at(h.now() + 3.0 * 3600.0)));
    h.sw.usage_store
        .record(
            &BTreeMap::from([("1".to_owned(), FetchRecord::success(Some(reading.clone())))]),
            &ids("1"),
            None,
            None,
        )
        .unwrap();
    refuse(&h, "1", 3600.0);
    h.advance(400.0);
    let outcome = tick(
        &h,
        &net,
        &[("1", reading), ("2", u(40.0)), ("3", u(10.0))],
        &[],
    );
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.reasons());
    assert_eq!(switches(&h), vec![(1, 3, trigger.to_owned())]);
    assert_eq!(net.counts(), counts(&[("2", 1), ("3", 1)]));
}

#[test]
fn a_frozen_reading_at_its_limit_leaves_at_once() {
    frozen_reading_over_its_line(100.0, "at-limit");
}

#[test]
fn a_frozen_reading_over_its_line_leaves_at_once() {
    frozen_reading_over_its_line(95.0, "proactive");
}

#[test]
fn one_failed_refresh_of_a_recent_active_reading_is_trusted() {
    let (h, net) = harness(3);
    let usage = [("1", u(50.0)), ("2", u(10.0)), ("3", u(20.0))];
    tick(&h, &net, &usage, &[]);
    refuse(&h, "1", 600.0);
    h.advance(120.0);
    h.clear_events();
    assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
    assert_eq!(unhealthy(&h), 0);
    assert_eq!(h.reasons(), vec!["below-threshold"]);
}

#[test]
fn a_non_429_ask_is_bounded_at_its_own_trust_ceiling() {
    // A non-429 Retry-After (Cloudflare 503s carry one) passes through below
    // the row's own trust ceiling and is bounded AT it above, never parking a
    // row past the point `entries()` reads it unknown.
    for ask in [601.0, 3600.0] {
        assert_eq!(failure_backoff_s(1, Some(ask), false), ask);
    }
    for ask in [
        3601.0,
        4500.0,
        7200.0,
        10_000.0,
        20_000.0,
        86_400.0,
        f64::INFINITY,
    ] {
        assert_eq!(
            failure_backoff_s(1, Some(ask), false),
            TRUST_MAX_AGE_S,
            "ask {ask}"
        );
    }
    // An overflow literal parses to inf; it must land on the ceiling.
    assert_eq!(
        failure_backoff_s(1, Some("1e400".parse().unwrap()), false),
        TRUST_MAX_AGE_S
    );
    // The 429 arm's own margin and bound are unaffected.
    assert_eq!(failure_backoff_s(1, Some(3600.0), true), 4500.0);
    assert_eq!(failure_backoff_s(1, Some(f64::INFINITY), true), 4500.0);
}

/// `decision_at`: `decision_value() is None` with the clock landed exactly
/// on `checkpoint`, having recorded a 429 every `stride` seconds.
fn decision_at(stride: f64, checkpoint: f64) -> bool {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    let store = &h.sw.usage_store;
    let t0 = h.now();
    store
        .record(
            &BTreeMap::from([(
                "1".to_owned(),
                FetchRecord::success(Some(usage(50.0, Some(&iso_at(t0 + 1800.0))))),
            )]),
            &ids("1"),
            None,
            None,
        )
        .unwrap();
    let mut elapsed = 0.0;
    while elapsed < checkpoint {
        store
            .record(
                &BTreeMap::from([(
                    "1".to_owned(),
                    FetchRecord::failure("http-429", Some(3600.0)),
                )]),
                &ids("1"),
                None,
                None,
            )
            .unwrap();
        let step = stride.min(checkpoint - elapsed);
        h.advance(step);
        elapsed += step;
    }
    assert!((h.now() - t0 - checkpoint).abs() < 1e-6);
    store.entries::<&str>(&ids("1"), &[])["1"]
        .decision_value()
        .is_none()
}

#[test]
fn shortening_a_429_wait_cannot_move_when_the_row_goes_unknown() {
    // The instant the row goes unknown is fixed by the last SUCCESSFUL fetch;
    // no choice of backoff moves it. Sampled at fixed instants either side of
    // the window's reset, for two cadences with no common divisor.
    for (checkpoint, expect_unknown) in [(1799.0, false), (1801.0, true)] {
        let hammered = decision_at(37.0, checkpoint);
        let honored = decision_at(1801.0, checkpoint);
        assert_eq!(
            (hammered, honored),
            (expect_unknown, expect_unknown),
            "at +{checkpoint}s"
        );
    }
}

#[test]
fn a_re_block_chain_spends_one_request_per_block() {
    // The budget a re-block chain threatens is a request count: each block
    // costs exactly one poll.
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    let store = &h.sw.usage_store;
    let t0 = h.now();
    store
        .record(
            &BTreeMap::from([("1".to_owned(), FetchRecord::success(Some(u(50.0))))]),
            &ids("1"),
            None,
            None,
        )
        .unwrap();
    let mut polls = 0;
    for _ in 0..4 {
        polls += 1;
        store
            .record(
                &BTreeMap::from([(
                    "1".to_owned(),
                    FetchRecord::failure("http-429", Some(3600.0)),
                )]),
                &ids("1"),
                None,
                None,
            )
            .unwrap();
        set_now(&h, entry(&h, "1").backoff_until.unwrap_or(0.0));
    }
    assert_eq!(polls, 4);
    assert!(h.now() - t0 >= 4.0 * 3600.0);
}

fn record_reading(h: &EngineHarness, reading: Value) {
    h.sw.usage_store
        .record(
            &BTreeMap::from([("1".to_owned(), FetchRecord::success(Some(reading)))]),
            &ids("1"),
            None,
            None,
        )
        .unwrap();
}

fn record_failure(h: &EngineHarness, error: &str, retry_after_s: f64) {
    h.sw.usage_store
        .record(
            &BTreeMap::from([(
                "1".to_owned(),
                FetchRecord::failure(error, Some(retry_after_s)),
            )]),
            &ids("1"),
            None,
            None,
        )
        .unwrap();
}

fn backoff_until_fable(h: &EngineHarness) -> f64 {
    h.sw.usage_store.entries(&ids("1"), &["Fable"])["1"]
        .backoff_until
        .unwrap()
}

#[test]
fn the_margin_is_not_traded_away_for_a_dead_scoped_window() {
    // The wait stays deadline + margin whatever the scoped window says.
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    let t0 = h.now();
    record_reading(
        &h,
        json!({
            "five_hour": {"pct": 50.0, "resets_at": iso_at(t0 + 14400.0)},
            "seven_day": {"pct": 10.0, "resets_at": iso_at(t0 + 400000.0)},
            "scoped": [{"name": "Fable", "pct": 60.0, "resets_at": iso_at(t0 + 1800.0)}],
        }),
    );
    record_failure(&h, "http-429", 3600.0);
    assert_eq!(backoff_until_fable(&h) - t0, 4500.0);
}

#[test]
fn an_expired_trust_does_not_turn_one_block_into_a_request_storm() {
    // Spent trust is not a licence to retry: the server's ask still governs.
    let block_s = 3600.0;
    let h = EngineHarness::with(|s| s.model = Some("Fable".into()));
    h.seed(1, "a@example.com");
    let t0 = h.now();
    record_reading(
        &h,
        json!({
            "five_hour": {"pct": 50.0, "resets_at": iso_at(t0 + 1800.0)},
            "seven_day": {"pct": 10.0, "resets_at": iso_at(t0 + 400000.0)},
        }),
    );
    let mut requests = 0;
    while h.now() - t0 < block_s && requests < 40 {
        requests += 1;
        // Retry-After counts down to a FIXED deadline.
        let remaining = block_s - (h.now() - t0);
        record_failure(&h, "http-429", remaining);
        set_now(&h, backoff_until_fable(&h));
    }
    let landed = h.now() - t0;
    assert!(requests <= 2, "{requests} requests inside one block");
    assert!(
        landed >= block_s + RETRY_AFTER_MARGIN_S,
        "landed at +{landed}"
    );
    // The PARK BOUND itself: an ask genuinely past the cap.
    assert_eq!(
        failure_backoff_s(1, Some(4000.0), true),
        RETRY_AFTER_FLOOR_CAP_S
    );
}

#[test]
fn the_trim_never_lands_inside_the_re_block_band() {
    // A 429 wait must clear the whole MEASURED re-block band (a literal,
    // independent of RETRY_AFTER_MARGIN_S).
    const MEASURED_BAND_S: f64 = 900.0;
    let h = EngineHarness::with(|s| s.model = Some("Fable".into()));
    h.seed(1, "a@example.com");
    let t0 = h.now();
    record_reading(
        &h,
        json!({
            "five_hour": {"pct": 50.0, "resets_at": iso_at(t0 + 7200.0)},
            "seven_day": {"pct": 10.0, "resets_at": iso_at(t0 + 30.0 * 86400.0)},
            "scoped": [{"name": "Fable", "pct": 60.0, "resets_at": iso_at(t0 + 4000.0)}],
        }),
    );
    record_failure(&h, "http-429", 3600.0);
    assert!(backoff_until_fable(&h) - t0 >= 3600.0 + MEASURED_BAND_S);
}

#[test]
fn a_re_block_chain_does_not_shorten_its_own_waits() {
    // Every block waits deadline + margin, however deep into the chain.
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    let t0 = h.now();
    record_reading(
        &h,
        json!({
            "five_hour": {"pct": 50.0, "resets_at": iso_at(t0 + 16000.0)},
            "seven_day": {"pct": 0.0},
        }),
    );
    for block in 0..4 {
        record_failure(&h, "http-429", 3600.0);
        let waited = entry(&h, "1").backoff_until.unwrap() - h.now();
        assert_eq!(waited, 4500.0, "block {block}");
        h.advance(waited);
    }
}

#[test]
fn a_non_429_recorded_through_record_does_not_take_the_margin() {
    // The call-site wiring: a non-429 recorded through `record()` waits its
    // own trust ceiling, not the 429-only margin.
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    record_reading(&h, u(50.0));
    h.advance(120.0);
    assert!(
        entry(&h, "1").decision_value().is_some(),
        "premise: last_good trusted"
    );
    let t1 = h.now();
    let ask = (TRUST_MAX_AGE_S + RETRY_AFTER_FLOOR_CAP_S) / 2.0;
    record_failure(&h, "http-503", ask);
    assert_eq!(entry(&h, "1").backoff_until.unwrap() - t1, TRUST_MAX_AGE_S);
}

#[test]
fn all_exhausted_escalation_preserves_wider_plan() {
    let (h, net) = harness(3);
    let usage = [("1", u(100.0)), ("2", u(100.0)), ("3", u(100.0))];
    assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::Blocked);
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1), ("3", 1)]));
    // A wider plan learned after repeated 429s survives the escalation.
    h.sw.usage_store
        .set_poll_plan(
            &BTreeMap::from([("2".to_owned(), (Some(h.now() + 1800.0), Some(1800.0)))]),
            &ids("2"),
        )
        .unwrap();
    h.advance(NO_RESET_FALLBACK_S);
    assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::Blocked);
    assert_eq!(net.count("2"), 1);
}

#[test]
fn exhausted_candidate_keeps_a_bounded_poll_plan() {
    let (h, net) = harness(3);
    let usage = [
        ("1", u(50.0)),
        ("2", usage(100.0, Some("2026-07-05T12:00:00Z"))),
        ("3", u(20.0)),
    ];
    for _ in 0..3 {
        tick(&h, &net, &usage, &[]);
        h.advance(60.0);
    }
    assert_eq!(net.count("2"), 1);
    let e = entry(&h, "2");
    assert_eq!(e.poll_interval_s, Some(EXHAUSTED_INTERVAL_S));
    assert!(
        e.next_poll_at.unwrap()
            <= e.fetched_at.unwrap() + EXHAUSTED_INTERVAL_S * (1.0 + JITTER_FRAC)
    );
}

#[test]
fn poll_never_scheduled_past_a_window_reset() {
    // The candidate's 5h window resets in 90s, sooner than its 300s interval:
    // the next poll is clamped to reset + slack.
    let (h, net) = harness(2);
    let reset_ts = h.now() + 90.0;
    tick(
        &h,
        &net,
        &[("1", u(50.0)), ("2", usage(40.0, Some(&iso_at(reset_ts))))],
        &[],
    );
    let e = entry(&h, "2");
    assert!((e.next_poll_at.unwrap() - (reset_ts + RESET_SLACK_S)).abs() < 1e-6);
    // Learned cadence untouched by the clamp.
    assert_eq!(e.poll_interval_s, Some(CANDIDATE_DEFAULT_INTERVAL_S));
}

#[test]
fn movement_adapts_poll_interval() {
    let (h, net) = harness(2);
    let interval = || entry(&h, "2").poll_interval_s;
    tick(&h, &net, &[("1", u(50.0)), ("2", u(10.0))], &[]);
    assert_eq!(interval(), Some(CANDIDATE_DEFAULT_INTERVAL_S));
    h.advance(180.0);
    tick(&h, &net, &[("1", u(50.0)), ("2", u(10.0))], &[]); // not due yet
    assert_eq!(net.count("2"), 1);
    h.advance(120.0);
    tick(&h, &net, &[("1", u(50.0)), ("2", u(10.0))], &[]); // unmoved: x1.5
    assert_eq!(net.count("2"), 2);
    assert_eq!(interval(), Some(450.0));
    h.advance(450.0);
    tick(&h, &net, &[("1", u(50.0)), ("2", u(20.0))], &[]); // moved 10 pts
    assert_eq!(net.count("2"), 3);
    assert_eq!(interval(), Some(225.0)); // halved while moving
}

fn expired_live(h: &EngineHarness) {
    std::fs::write(
        h.base.home.join(".claude").join(".credentials.json"),
        pyjson::dumps(&json!({"claudeAiOauth": {
            "accessToken": "sk-live", "refreshToken": "rt-live", "expiresAt": 1000}})),
    )
    .unwrap();
}

#[test]
fn idle_hold_skips_candidate_polling() {
    // The active token expired locally; the first tick attempts the locked
    // refresh, which fails transiently, so the row backs off and later ticks
    // surface the expired sentinel statically: idle-hold, no candidate polled.
    let (h, net) = harness(3);
    expired_live(&h);
    // The backup must be expired too, or it would be restored without a POST.
    h.seed_expiring(1, "a@example.com", 1000);
    h.sw.hooks
        .set_refresh(Arc::new(|_| RefreshOutcome::failed("network")));
    let usage = [("2", u(10.0)), ("3", u(20.0))];
    assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
    h.advance(10.0); // still inside the 30s failure backoff
    net.clear();
    assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
    assert_eq!(net.counts(), BTreeMap::new());
    assert_eq!(h.reasons().last().unwrap(), "active-idle");
}

#[test]
fn poll_event_carries_fetch_errors() {
    let (h, net) = harness_with(2, |s| s.unhealthy_ticks = 3);
    tick(&h, &net, &[("2", u(10.0))], &[("1", "http-429")]);
    let poll = h
        .events()
        .into_iter()
        .find(|e| matches!(e.kind, EventKind::Poll { .. }))
        .unwrap();
    let EventKind::Poll { fetch_errors, .. } = &poll.kind else {
        unreachable!()
    };
    assert_eq!(fetch_errors.get("1").map(String::as_str), Some("http-429"));
    assert!(poll.human().contains("http-429"));
    assert_eq!(poll.to_json()["fetchErrors"], json!({"1": "http-429"}));
}

#[test]
fn quarantined_candidate_never_consumes_the_poll_slot() {
    let (h, net) = harness(3);
    h.engine
        .quarantine("2", "b@example.com", "invalid_grant")
        .unwrap();
    let usage = [("1", u(50.0)), ("2", u(10.0)), ("3", u(20.0))];
    for _ in 0..3 {
        tick(&h, &net, &usage, &[]);
        h.advance(60.0);
    }
    // The alternate slot always went to account 3.
    assert!(!net.counts().contains_key("2"));
    assert!(net.count("3") >= 1);
}

#[test]
fn disabled_account_polled_after_switchable_candidates_without_escalating() {
    let (h, net) = harness(3);
    h.sw.set_account_disabled("3", true).unwrap();
    // t0: switchable candidate 2 takes the alternate slot.
    tick(
        &h,
        &net,
        &[("1", u(50.0)), ("2", u(10.0)), ("3", u(20.0))],
        &[],
    );
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1)]));
    // t60: candidate 2 not due yet, so disabled account 3 is polled for the
    // store-only display surfaces.
    h.advance(60.0);
    tick(
        &h,
        &net,
        &[("1", u(50.0)), ("2", u(10.0)), ("3", u(20.0))],
        &[],
    );
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1), ("3", 1)]));
    // Escalation refreshes switchable candidates only.
    h.advance(360.0);
    tick(
        &h,
        &net,
        &[("1", u(80.0)), ("2", u(10.0)), ("3", u(20.0))],
        &[],
    );
    assert_eq!(net.counts(), counts(&[("1", 2), ("2", 2), ("3", 1)]));
}

#[test]
fn expired_active_enters_idle_hold_even_during_backoff() {
    // The owned+expired sentinel must not be hidden by the active row's
    // failure backoff, or the engine counts toward a spurious failover.
    let (h, net) = harness(3);
    expired_live(&h);
    refuse(&h, "1", 600.0);
    let outcome = tick(&h, &net, &[("2", u(10.0)), ("3", u(20.0))], &[]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(unhealthy(&h), 0);
    assert_eq!(h.reasons(), vec!["active-idle"]);
}

#[test]
fn consume_first_hold_never_escalates_below_threshold() {
    // A below-threshold consume-first tick that holds keeps the O(1)
    // baseline: the phase-2 escalation is for ticks that would switch.
    let (h, net) = harness_with(3, |s| s.strategy = "consume-first".into());
    let usage = [
        ("1", usage7(50.0, 20.0, R_SOON)),
        ("2", usage7(10.0, 10.0, R_LATER)),
        ("3", usage7(10.0, 10.0, R_LATEST)),
    ];
    let fetch_sets = spy_fetches(&h, false);
    for _ in 0..4 {
        assert_eq!(tick(&h, &net, &usage, &[]), TickOutcome::NoAction);
        h.advance(60.0);
    }
    assert_eq!(net.counts(), counts(&[("1", 2), ("2", 1), ("3", 1)]));
    assert!(
        !fetch_sets
            .lock()
            .unwrap()
            .contains(&set_of(&["1", "2", "3"]))
    );
}

#[test]
fn consume_first_stale_target_holds_then_switches() {
    // When phase 2 cannot freshen the chosen target (backoff), the freshness
    // gate holds with stale-usage; once the backoff lapses the switch lands.
    let (h, net) = harness_with(3, |s| s.strategy = "consume-first".into());
    let view_a = [
        ("1", usage7(50.0, 20.0, R_SOON)),
        ("2", usage7(10.0, 10.0, R_LATER)),
        ("3", usage7(10.0, 10.0, R_LATEST)),
    ];
    tick(&h, &net, &view_a, &[]); // t0: fetches 1, 2
    h.advance(60.0);
    tick(&h, &net, &view_a, &[]); // t60: fetches 3
    assert_eq!(net.counts(), counts(&[("1", 1), ("2", 1), ("3", 1)]));
    // #2 enters a backoff; its entry ages past the serve TTL but stays
    // decision-trusted.
    refuse(&h, "2", 600.0);
    h.advance(181.0);
    h.clear_events();
    let view_b = [
        ("1", usage7(50.0, 20.0, R_LATEST)),
        ("2", usage7(10.0, 10.0, R_LATER)),
        ("3", usage7(10.0, 10.0, R_LATEST)),
    ];
    assert_eq!(tick(&h, &net, &view_b, &[]), TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert!(
        h.reasons().contains(&"stale-usage".to_owned()),
        "{:?}",
        h.reasons()
    );
    assert_eq!(net.count("2"), 1); // the backoff kept every refetch off #2
    h.clear_events();
    h.advance(700.0);
    assert_eq!(tick(&h, &net, &view_b, &[]), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(h.switches()[0].0, "consume-first");
}

#[test]
fn sentinel_slot_does_not_starve_the_other_alternates() {
    // A live session's refused credential makes #2 a fetch-path sentinel every
    // tick. The picker keys on the last attempt, so the no-op pick rotates to
    // the back and the healthy alternate is polled when due.
    let (h, net) = harness(3);
    let session_creds = pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "sk-session-2",
        "refreshToken": "rt-session-2",
        "expiresAt": ((h.now() + 7200.0) * 1000.0) as i64,
    }}));
    let dir = h.sw.session_dir("2", "b@example.com");
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(dir.join(".credentials.json"), &session_creds).unwrap();
    std::fs::write(
        dir.join(".claude.json"),
        pyjson::dumps(&json!({"oauthAccount": {"emailAddress": "b@example.com"}})),
    )
    .unwrap();
    let pid = std::process::id();
    std::fs::write(
        dir.join("sessions").join(format!("{pid}.json")),
        format!("{{\"pid\": {pid}}}"),
    )
    .unwrap();
    let c = net.counts.clone();
    let session = session_creds.clone();
    h.on_usage(move |_, call| {
        *c.lock()
            .unwrap()
            .entry(call.account_num.to_owned())
            .or_insert(0) += 1;
        if call.credentials == session {
            return UsageOutcome {
                error: Some("http-401".into()),
                ..Default::default()
            };
        }
        UsageOutcome {
            usage: Some(u(10.0)),
            ..Default::default()
        }
    });
    let fetch_sets = spy_fetches(&h, true);
    for _ in 0..8 {
        // t0 .. t420
        assert_eq!(h.engine.tick(), TickOutcome::NoAction, "{:?}", h.reasons());
        h.advance(60.0);
    }
    // The refused credential drew exactly one request, then its stamp held.
    assert_eq!(net.count("2"), 1);
    assert!(net.count("3") >= 1);
    // An idle tick still re-derives the stamped slot at zero request cost.
    assert_eq!(
        fetch_sets.lock().unwrap()[..3],
        [set_of(&["1", "2"]), set_of(&["3"]), set_of(&["2"])]
    );
}
