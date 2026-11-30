//! `tests/test_weekly_only_strategies.py`: an account with no five-hour
//! window (verified Ultra accounts) is handled on its weekly windows alone.
//! The engine runs in dry-run mode.

use serde_json::{Value, json};

use crate::autoswitch::testkit::{EngineHarness, U, iso_at};
use crate::autoswitch::{EventKind, TickOutcome};
use crate::oauth::UsageOutcome;
use crate::poll_policy::{self, PlanInput};
use crate::settings::AutoSwitchSettings;
use crate::switcher::testkit::Harness;

fn harness(accounts: i64, edit: impl FnOnce(&mut AutoSwitchSettings)) -> EngineHarness {
    let mut h = EngineHarness::with(edit);
    for n in 1..=accounts {
        h.seed(n, &format!("account{n}@example.com"));
    }
    h.make_live("account1@example.com", 1);
    h.rebuild(true);
    h
}

fn weekly_at(now: f64, pct: f64, reset_in: Option<f64>) -> Value {
    let mut window = json!({"pct": pct});
    if let Some(r) = reset_in {
        window["resets_at"] = json!(iso_at(now + r));
    }
    json!({"seven_day": window})
}

fn weekly(h: &EngineHarness, pct: f64) -> Value {
    weekly_at(h.now(), pct, Some(3600.0))
}

fn weekly_in(h: &EngineHarness, pct: f64, reset_in: f64) -> Value {
    weekly_at(h.now(), pct, Some(reset_in))
}

fn with(mut v: Value, key: &str, extra: Value) -> Value {
    v[key] = extra;
    v
}

fn targets(h: &EngineHarness) -> Vec<i64> {
    h.switches().into_iter().map(|(_, n)| n).collect()
}

const STRATEGIES: [&str; 3] = ["best", "consume-first", "priority-consume-first"];

#[test]
fn weekly_only_active_can_switch_to_weekly_only_candidate() {
    for strategy in STRATEGIES {
        let h = harness(3, |s| s.strategy = strategy.into());
        let outcome = h.tick_with_usage(&[
            ("1", U::val(weekly_in(&h, 95.0, 7200.0))),
            ("2", U::val(weekly(&h, 20.0))),
            (
                "3",
                U::val(with(
                    weekly_in(&h, 30.0, 10800.0),
                    "five_hour",
                    json!({"pct": 10}),
                )),
            ),
        ]);
        assert_eq!(outcome, TickOutcome::Switched, "{strategy}");
        assert_eq!(targets(&h), vec![2], "{strategy}");
    }
}

#[test]
fn auto_skips_exhausted_weekly_and_unknown_candidates() {
    for strategy in STRATEGIES {
        let h = harness(4, |s| s.strategy = strategy.into());
        let outcome = h.tick_with_usage(&[
            ("1", U::val(weekly_in(&h, 100.0, 7200.0))),
            ("2", U::val(weekly(&h, 100.0))),
            ("3", U::None),
            ("4", U::val(weekly_in(&h, 30.0, 10800.0))),
        ]);
        assert_eq!(outcome, TickOutcome::Switched, "{strategy}");
        assert_eq!(targets(&h), vec![4], "{strategy}");
    }
}

#[test]
fn weekly_only_holds_below_the_weekly_switch_line() {
    let h = harness(3, |s| {
        s.threshold = 90.0;
        s.weekly_threshold = Some(97.0);
    });
    let outcome = h.tick_with_usage(&[
        ("1", U::val(weekly(&h, 95.0))),
        ("2", U::val(weekly(&h, 20.0))),
        ("3", U::val(weekly(&h, 30.0))),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert!(targets(&h).is_empty());
    match &h.events().last().unwrap().kind {
        EventKind::NoSwitch { detail, .. } => assert_eq!(detail, "7d 95% < 97%"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn weekly_only_switches_at_the_weekly_switch_line() {
    let h = harness(3, |s| {
        s.threshold = 90.0;
        s.weekly_threshold = Some(97.0);
    });
    let outcome = h.tick_with_usage(&[
        ("1", U::val(weekly(&h, 98.0))),
        ("2", U::val(weekly(&h, 20.0))),
        ("3", U::val(weekly(&h, 30.0))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(targets(&h), vec![2]);
}

#[test]
fn scoped_limit_still_binds_without_a_five_hour_window() {
    let h = harness(3, |s| {
        s.model = Some("Fable".into());
        s.weekly_threshold = Some(97.0);
    });
    let fable = |pct: f64| json!([{"name": "Fable", "pct": pct}]);
    let outcome = h.tick_with_usage(&[
        ("1", U::val(with(weekly(&h, 20.0), "scoped", fable(100.0)))),
        ("2", U::val(with(weekly(&h, 10.0), "scoped", fable(100.0)))),
        ("3", U::val(with(weekly(&h, 30.0), "scoped", fable(20.0)))),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(targets(&h), vec![3]);
}

#[test]
fn manual_usage_strategies_skip_exhausted_weekly_candidate() {
    for strategy in ["best", "next-available"] {
        let h = Harness::new();
        h.on_profile(|_| None);
        h.init();
        for n in 1..=3 {
            h.seed(n, &format!("account{n}@example.com"));
        }
        h.make_live("account1@example.com", 1);
        let now = crate::oauth::epoch_secs(h.env.clock.now());
        h.on_usage(move |_, call| {
            let pct = match call.account_num {
                "1" => 95.0,
                "2" => 100.0,
                _ => 30.0,
            };
            UsageOutcome {
                usage: Some(weekly_at(now, pct, Some(3600.0))),
                ..Default::default()
            }
        });
        h.sw.switch(Some(strategy), true, &[] as &[&str], None)
            .unwrap();
        assert_eq!(h.seq()["activeAccountNumber"], json!(3), "{strategy}");
    }
}

#[test]
fn weekly_only_polling_responds_to_burn_and_imminent_reset() {
    let now = 1_000_000.0;
    let no_models: &[&str] = &[];
    let plan = |prev: Value, new: Value| {
        poll_policy::plan_after_fetch(
            &PlanInput {
                prev_interval_s: Some(300.0),
                prev_usage: Some(&prev),
                new_usage: Some(&new),
                is_active: true,
                threshold: 90.0,
                models: no_models,
                recent_429: false,
                now,
                weekly_threshold: None,
            },
            &mut || 0.5,
        )
    };
    let (next_poll, interval) = plan(
        weekly_at(now, 80.0, Some(3600.0)),
        weekly_at(now, 85.0, Some(3600.0)),
    );
    assert_eq!(interval, poll_policy::URGENT_INTERVAL_S);
    assert_eq!(next_poll, now + poll_policy::URGENT_INTERVAL_S);

    // Flat usage backs off, but its next reset still caps the deadline.
    let (next_poll, interval) = plan(
        weekly_at(now, 80.0, Some(10.0)),
        weekly_at(now, 80.0, Some(10.0)),
    );
    assert_eq!(next_poll, now + 10.0 + poll_policy::RESET_SLACK_S);
    assert!(next_poll < now + interval);
}
