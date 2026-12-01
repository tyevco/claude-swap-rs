//! tests/test_autoswitch.py: `TestActiveStaleLanding`, `TestApiKeyAccounts`,
//! `TestFreshening`, `TestQuarantineLifecycle`, `TestDryRunAndNoOp`,
//! `TestEventsShape`, `TestRunLoop`, `TestLoopObeysThePollPlan`,
//! `TestSessionThreshold`, `TestPctLabel`, `TestTokenIdentity`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::autoswitch::testkit::{EngineHarness, U, entry_for, usage};
use crate::autoswitch::{AutoSwitchEvent, EventKind, TickOutcome, pct_label};
use crate::oauth::{Identity, RefreshOutcome};
use crate::poll_policy;
use crate::pyjson;
use crate::switcher::PollInputs;
use crate::usage_store::UsageEntry;
use crate::{Error, testlog};

const R_SOON: &str = "2024-01-05T00:00:00Z";
const R_LATER: &str = "2024-01-08T00:00:00Z";
const R_LATEST: &str = "2024-01-10T00:00:00Z";

/// `_usage7`: an explicit 7-day window.
fn usage7(pct5: f64, pct7: f64, reset7: Option<&str>) -> Value {
    let mut seven = json!({"pct": pct7});
    if let Some(r) = reset7 {
        seven["resets_at"] = json!(r);
    }
    json!({"five_hour": {"pct": pct5}, "seven_day": seven})
}

fn entries(pairs: Vec<(&str, UsageEntry)>) -> BTreeMap<String, UsageEntry> {
    pairs.into_iter().map(|(n, e)| (n.to_owned(), e)).collect()
}

fn first_trigger(h: &EngineHarness) -> String {
    h.switches().first().expect("a switch event").0.clone()
}

fn triggers(h: &EngineHarness) -> Vec<String> {
    h.switches().into_iter().map(|(t, _)| t).collect()
}

fn no_switch_details(h: &EngineHarness) -> Vec<String> {
    h.events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::NoSwitch { detail, .. } => Some(detail),
            _ => None,
        })
        .collect()
}

fn creds(access: &str, refresh: &str, expires_at: Option<i64>) -> String {
    let mut blob = json!({"accessToken": access, "refreshToken": refresh});
    if let Some(e) = expires_at {
        blob["expiresAt"] = json!(e);
    }
    pyjson::dumps(&json!({ "claudeAiOauth": blob }))
}

fn write_creds(h: &EngineHarness, num: &str, email: &str, c: &str) {
    h.sw.write_account_credentials(num, email, c).unwrap();
}

fn mark_api_key(h: &EngineHarness, num: i64) {
    h.set_record(num, "kind", json!("api_key"));
}

fn identity(uuid: &str, email: &str, org: &str) -> Option<Identity> {
    Some(Identity {
        uuid: uuid.into(),
        email: Some(email.into()),
        organization_uuid: Some(org.into()),
    })
}

fn refreshed(credentials: &str, token_account: Option<Identity>) -> RefreshOutcome {
    RefreshOutcome {
        credentials: Some(credentials.into()),
        token_account,
        ..Default::default()
    }
}

/// A `cswap run` session-mode Claude Code live against the slot: a session
/// record naming this (alive) test process. Its callers are Unix-only.
#[cfg(unix)]
fn make_live_session(h: &EngineHarness, num: &str, email: &str) {
    let dir = h.sw.session_dir(num, email).join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let pid = std::process::id();
    std::fs::write(
        dir.join(format!("{pid}.json")),
        json!({"pid": pid}).to_string(),
    )
    .unwrap();
}

// -- TestActiveStaleLanding ---------------------------------------------------
// Where the engine may go when a 429 keeps the active account's usage from
// being read (`active_reading_blind`).

/// The active account: read `age` seconds ago, refused since. `trusted` is
/// whether the store still serves that reading.
fn blind(value: Value, now: f64, age: f64, trusted: bool) -> UsageEntry {
    UsageEntry {
        last_good: Some(value),
        fetched_at: Some(now - age),
        age_s: Some(age),
        consecutive_failures: 3,
        last_error: Some("http-429".into()),
        backoff_until: Some(now + 3000.0),
        trust_extended: trusted,
        ..Default::default()
    }
}

/// A peer: read `age` seconds ago, `failures` refusals since.
fn read(value: Value, now: f64, age: f64, failures: i64) -> UsageEntry {
    UsageEntry {
        last_good: Some(value),
        fetched_at: Some(now - age),
        age_s: Some(age),
        consecutive_failures: failures,
        last_error: (failures > 0).then(|| "http-429".into()),
        trust_extended: failures > 0,
        ..Default::default()
    }
}

fn stale_harness(
    accounts: i64,
    edit: impl FnOnce(&mut crate::settings::AutoSwitchSettings),
) -> EngineHarness {
    let h = EngineHarness::with(|s| {
        s.unhealthy_ticks = 1;
        edit(s);
    });
    let emails = ["a@example.com", "b@example.com", "c@example.com"];
    for num in 1..=accounts {
        h.seed(num, emails[num as usize - 1]);
    }
    h.make_live("a@example.com", 1);
    h
}

#[test]
fn only_a_measured_account_with_room_is_a_landing() {
    // (peer pct, age, failures, lands). Under `best` the frozen 70% is not
    // compared against: 74% would not beat it.
    for (peer_pct, age, failures, lands) in [
        (74.0, 0.0, 0, true),
        (98.0, 0.0, 0, false),   // over its line
        (85.0, 0.0, 0, false),   // under it, by less than the margin
        (10.0, 200.0, 0, false), // older than the serve TTL
        (10.0, 60.0, 1, false),  // recent, refused since
    ] {
        let h = stale_harness(2, |_| {});
        let now = h.now();
        let outcome = h.tick_with_entries(entries(vec![
            ("1", blind(usage(70.0, None), now, 900.0, true)),
            ("2", read(usage(peer_pct, None), now, age, failures)),
        ]));
        if lands {
            assert_eq!(outcome, TickOutcome::Switched);
            assert_eq!(first_trigger(&h), "active-stale");
            assert_eq!(h.active_number(), Some(2));
        } else {
            // Staying is "nothing to do", never "blocked".
            assert_eq!(outcome, TickOutcome::NoAction, "peer {peer_pct}");
            assert_eq!(h.active_number(), Some(1));
            assert_eq!(h.reasons(), vec!["no-verified-target"]);
            assert_eq!(
                no_switch_details(&h)[0],
                "5h 70% read 15m ago, usage refresh rate-limited; staying: no other account \
                 has a recent reading with room to spare"
            );
        }
    }
}

#[test]
fn the_landing_with_the_most_room_wins() {
    let h = stale_harness(3, |_| {});
    let now = h.now();
    let outcome = h.tick_with_entries(entries(vec![
        ("1", blind(usage(70.0, None), now, 900.0, true)),
        ("2", read(usage(40.0, None), now, 0.0, 0)),
        ("3", read(usage(20.0, None), now, 0.0, 0)),
    ]));
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn consume_first_lands_on_the_soonest_weekly_reset() {
    // A move away, not the below-line nudge: a later reset qualifies too.
    let h = stale_harness(3, |s| s.strategy = "consume-first".into());
    let now = h.now();
    let outcome = h.tick_with_entries(entries(vec![
        (
            "1",
            blind(usage7(20.0, 20.0, Some(R_SOON)), now, 900.0, true),
        ),
        ("2", read(usage7(10.0, 10.0, Some(R_LATEST)), now, 0.0, 0)),
        ("3", read(usage7(40.0, 40.0, Some(R_LATER)), now, 0.0, 0)),
    ]));
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn priority_lands_on_the_highest_tier() {
    let h = stale_harness(3, |s| s.strategy = "priority-consume-first".into());
    h.sw.set_account_priority("3", Some(&json!(100))).unwrap();
    let now = h.now();
    let outcome = h.tick_with_entries(entries(vec![
        (
            "1",
            blind(usage7(20.0, 20.0, Some(R_SOON)), now, 900.0, true),
        ),
        ("2", read(usage7(10.0, 10.0, Some(R_SOON)), now, 0.0, 0)),
        ("3", read(usage7(40.0, 40.0, Some(R_LATER)), now, 0.0, 0)),
    ]));
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn a_blind_account_with_no_peer_says_why_it_stays() {
    // "Nothing to do" (exit 2), the same before and after the reading's
    // window resets inside the backoff.
    for (trusted, known) in [(true, "5h 70% read 15m ago"), (false, "no current reading")] {
        let h = stale_harness(1, |_| {});
        let outcome = h.tick_with_entries(entries(vec![(
            "1",
            blind(usage(70.0, None), h.now(), 900.0, trusted),
        )]));
        assert_eq!(outcome, TickOutcome::NoAction);
        assert_eq!(h.reasons(), vec!["no-verified-target"]);
        assert!(
            no_switch_details(&h)[0].starts_with(&format!("{known}, usage refresh rate-limited"))
        );
    }
}

#[test]
fn an_api_key_account_is_not_a_landing() {
    // The last resort is for an account that must be left; a blind one last
    // read below its line is not that.
    let h = stale_harness(2, |s| s.include_api_key_accounts = true);
    mark_api_key(&h, 2);
    let now = h.now();
    let outcome = h.tick_with_entries(entries(vec![
        ("1", blind(usage(70.0, None), now, 900.0, true)),
        (
            "2",
            UsageEntry {
                sentinel: Some("api key".into()),
                ..Default::default()
            },
        ),
    ]));
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
}

#[test]
fn no_proactive_return_to_the_account_left_blind_until_it_is_read() {
    // The 70% account 1 was left on is the number nobody trusted: no landing
    // for an ordinary move. The escape at the limit keeps its rule.
    let h = stale_harness(2, |_| {});
    let now = h.now();
    assert_eq!(
        h.tick_with_entries(entries(vec![
            ("1", blind(usage(70.0, None), now, 900.0, true)),
            ("2", read(usage(10.0, None), now, 0.0, 0)),
        ])),
        TickOutcome::Switched
    );
    h.advance(400.0); // past the cooldown
    h.clear_events();
    let now = h.now();
    let outcome = h.tick_with_entries(entries(vec![
        ("1", blind(usage(70.0, None), now, 1300.0, true)),
        ("2", read(usage(91.0, None), now, 0.0, 0)),
    ]));
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.active_number(), Some(2));
    assert_eq!(h.reasons(), vec!["no-qualifying-candidate"]);
    let outcome = h.tick_with_entries(entries(vec![
        ("1", blind(usage(70.0, None), now, 1300.0, true)),
        ("2", read(usage(100.0, None), now, 0.0, 0)),
    ]));
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(triggers(&h), vec!["at-limit"]);
}

#[test]
fn a_refresh_landing_while_the_peers_are_read_cancels_the_move() {
    // Another surface reads the active account between this tick's own
    // collection and its reading of the peers: the reason to leave is gone.
    let h = stale_harness(2, |_| {});
    let now = h.now();
    let before = entries(vec![
        ("1", blind(usage(70.0, None), now, 900.0, true)),
        ("2", read(usage(10.0, None), now, 0.0, 0)),
    ]);
    let mut after = before.clone();
    after.insert("1".into(), read(usage(12.0, None), now, 0.0, 0));
    let only_2: BTreeSet<String> = ["2".to_owned()].into();
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |_, fetch, _| {
            Ok(if fetch == Some(&only_2) {
                after.clone()
            } else {
                before.clone()
            })
        })));
    let outcome = h.engine.tick();
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(h.engine.runtime().unhealthy_ticks, 0);
    assert_eq!(h.reasons(), vec!["active-usage-refreshed"]);
}

#[test]
fn a_later_proactive_move_may_return_to_the_account_left_blind() {
    // Account 1 at a measured 80% is a fair landing once account 2 crosses
    // its line: the bar must not hold it to the untrusted 70%.
    let h = stale_harness(2, |_| {});
    let now = h.now();
    assert_eq!(
        h.tick_with_entries(entries(vec![
            ("1", blind(usage(70.0, None), now, 900.0, true)),
            ("2", read(usage(10.0, None), now, 0.0, 0)),
        ])),
        TickOutcome::Switched
    );
    h.advance(400.0);
    let now = h.now();
    let outcome = h.tick_with_entries(entries(vec![
        ("1", read(usage(80.0, None), now, 0.0, 0)),
        ("2", read(usage(91.0, None), now, 0.0, 0)),
    ]));
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(triggers(&h), vec!["active-stale", "proactive"]);
}

// -- TestApiKeyAccounts -------------------------------------------------------

#[test]
fn api_key_candidate_excluded_by_default() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed(2, "key@token.local");
    h.make_live("a@example.com", 1);
    mark_api_key(&h, 2);
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::sentinel("api key"))]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert_eq!(h.active_number(), Some(1));
}

fn api_key_fleet() -> EngineHarness {
    let h = EngineHarness::with(|s| s.include_api_key_accounts = true);
    h.seed(1, "a@example.com");
    h.seed(2, "key@token.local");
    h.seed(3, "c@example.com");
    h.make_live("a@example.com", 1);
    mark_api_key(&h, 2);
    h
}

#[test]
fn api_key_is_last_resort_when_included() {
    // A qualifying OAuth candidate wins over the API key.
    let h = api_key_fleet();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::sentinel("api key")),
        ("3", U::pct(10.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn api_key_used_when_oauth_exhausted() {
    let h = api_key_fleet();
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(100.0)),
        ("2", U::sentinel("api key")),
        ("3", U::pct(100.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
}

#[test]
fn active_api_key_idles_engine() {
    let h = EngineHarness::new();
    h.seed(1, "key@token.local");
    h.seed(2, "b@example.com");
    h.make_live("key@token.local", 1);
    mark_api_key(&h, 1);
    let outcome = h.tick_with_usage(&[("1", U::sentinel("api key")), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert_eq!(h.reasons(), vec!["active-api-key"]);
}

// -- TestFreshening -------------------------------------------------------------

fn now_ms(h: &EngineHarness) -> i64 {
    (h.now() * 1000.0) as i64
}

/// Record the POSTs; answer each with `outcome`.
fn refresh_with(h: &EngineHarness, outcome: RefreshOutcome) -> Arc<Mutex<Vec<String>>> {
    let posted = Arc::new(Mutex::new(Vec::new()));
    let seen = posted.clone();
    h.sw.hooks.set_refresh(Arc::new(move |c: &str| {
        seen.lock().unwrap().push(c.to_owned());
        outcome.clone()
    }));
    posted
}

#[test]
fn near_expiry_target_is_refreshed_and_persisted() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", now_ms(&h) + 60_000);
    h.make_live("a@example.com", 1);
    let rotated = creds("sk-2-new", "rt-2-new", Some(now_ms(&h) + 3_600_000));
    let live = h.base.home.join(".claude").join(".credentials.json");
    let before = std::fs::read_to_string(&live).unwrap();
    let posted = refresh_with(&h, refreshed(&rotated, None));
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::Switched, "{:?}", h.events());
    assert_eq!(posted.lock().unwrap().len(), 1);
    // The rotated token went through the backup and is now live.
    let after = std::fs::read_to_string(&live).unwrap();
    assert!(after.contains("sk-2-new"));
    assert_ne!(after, before);
}

#[test]
fn fresh_target_is_not_refreshed() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", now_ms(&h) + 3_600_000);
    h.make_live("a@example.com", 1);
    let posted = refresh_with(&h, RefreshOutcome::failed("transient"));
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert!(posted.lock().unwrap().is_empty());
}

#[test]
fn invalid_grant_quarantines_and_tries_next() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", 1); // long expired
    h.seed(3, "c@example.com");
    h.make_live("a@example.com", 1);
    refresh_with(&h, RefreshOutcome::failed("invalid_grant"));
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(20.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
    let q = h
        .events()
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::Quarantined { number, reason, .. } => Some((number, reason)),
            _ => None,
        })
        .unwrap();
    assert_eq!(q, ("2".to_owned(), "invalid_grant".to_owned()));
    assert!(h.state()["quarantine"].get("2").is_some());
}

#[test]
fn transient_failure_skips_without_quarantine() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", 1);
    h.make_live("a@example.com", 1);
    refresh_with(&h, RefreshOutcome::failed("transient"));
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::Error);
    assert_eq!(h.active_number(), Some(1));
    assert!(
        h.state()
            .get("quarantine")
            .is_none_or(|q| q.as_object().is_none_or(Map::is_empty))
    );
    assert!(h.kinds().contains(&"error"));
}

#[cfg(unix)]
#[test]
fn live_session_target_is_skipped_even_with_fresh_token() {
    // Auto never activates an account with a live `cswap run` session.
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", now_ms(&h) + 3_600_000);
    h.make_live("a@example.com", 1);
    make_live_session(&h, "2", "b@example.com");
    let posted = refresh_with(&h, RefreshOutcome::failed("transient"));
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(h.active_number(), Some(1));
}

#[cfg(unix)]
#[test]
fn live_session_near_expiry_is_skipped() {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", 1);
    h.make_live("a@example.com", 1);
    make_live_session(&h, "2", "b@example.com");
    let posted = refresh_with(&h, RefreshOutcome::failed("transient"));
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::Blocked);
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(h.active_number(), Some(1));
}

// -- TestQuarantineLifecycle -----------------------------------------------------

#[test]
fn quarantine_persists_across_engine_instances() {
    let h = EngineHarness::standard();
    h.engine
        .quarantine("2", "b@example.com", "invalid_grant")
        .unwrap();
    h.clear_events();
    let fresh_engine = h.make_engine(false);
    let now = h.now();
    let served: BTreeMap<String, UsageEntry> =
        [("1", U::pct(95.0)), ("2", U::pct(0.0)), ("3", U::pct(50.0))]
            .iter()
            .map(|(n, v)| ((*n).to_owned(), entry_for(v, now)))
            .collect();
    fresh_engine
        .hooks
        .set_entries(Some(Arc::new(move |_, _, _| Ok(served.clone()))));
    // 2 has the most headroom but is quarantined: 3 wins.
    assert_eq!(fresh_engine.tick(), TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn replaced_credentials_lift_quarantine() {
    let h = EngineHarness::standard();
    h.engine
        .quarantine("2", "b@example.com", "invalid_grant")
        .unwrap();
    // Re-logged in and re-captured: a new refresh token.
    write_creds(&h, "2", "b@example.com", &creds("sk-2b", "rt-2b", None));
    h.clear_events();
    let outcome =
        h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(0.0)), ("3", U::pct(50.0))]);
    assert!(h.kinds().contains(&"account-unquarantined"));
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(2));
    assert!(
        h.state()
            .get("quarantine")
            .is_none_or(|q| q.get("2").is_none())
    );
}

#[test]
fn state_lock_preserves_concurrent_writes() {
    let h = EngineHarness::standard();
    h.engine
        .mutate_state(|s| {
            s.insert(
                "quarantine".into(),
                json!({"3": {"email": "c@example.com", "reason": "invalid_grant",
                             "at": "x", "refreshTokenFingerprint": null}}),
            );
        })
        .unwrap();
    h.engine
        .mutate_state(|s| {
            s.insert("lastSwitchAt".into(), json!(123.0));
        })
        .unwrap();
    let state = h.state();
    assert_eq!(state["lastSwitchAt"], json!(123.0));
    assert!(state["quarantine"].get("3").is_some());
}

// -- TestDryRunAndNoOp --------------------------------------------------------------

fn two_accounts() -> EngineHarness {
    let h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    h
}

#[test]
fn dry_run_mutates_nothing() {
    let mut h = two_accounts();
    h.rebuild(true);
    let live = h.base.home.join(".claude").join(".credentials.json");
    let before = std::fs::read_to_string(&live).unwrap();
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::Switched);
    let dry = h.events().into_iter().find_map(|e| match e.kind {
        EventKind::Switch { dry_run, .. } => Some(dry_run),
        _ => None,
    });
    assert_eq!(dry, Some(true));
    assert_eq!(h.active_number(), Some(1));
    assert_eq!(std::fs::read_to_string(&live).unwrap(), before);
    assert!(h.state().is_empty());
}

#[test]
fn dry_run_never_freshens_or_quarantines() {
    // Freshening is a token rotation and quarantine a state write: dry-run
    // stops at the decision.
    let mut h = EngineHarness::new();
    h.seed(1, "a@example.com");
    h.seed_expiring(2, "b@example.com", 1);
    h.make_live("a@example.com", 1);
    h.rebuild(true);
    let backup_before = h.sw.read_account_credentials("2", "b@example.com");
    let posted = refresh_with(&h, RefreshOutcome::failed("invalid_grant"));
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert_eq!(outcome, TickOutcome::Switched);
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(
        h.sw.read_account_credentials("2", "b@example.com"),
        backup_before
    );
    assert!(h.state().is_empty());
}

#[test]
fn dry_run_does_not_release_quarantines() {
    let mut h = two_accounts();
    h.engine
        .quarantine("2", "b@example.com", "invalid_grant")
        .unwrap();
    // A real tick would lift the quarantine after this.
    write_creds(&h, "2", "b@example.com", &creds("n", "n", None));
    h.clear_events();
    h.rebuild(true);
    let before = h.state();
    let outcome = h.tick_with_usage(&[("1", U::pct(95.0)), ("2", U::pct(10.0))]);
    assert!(!h.kinds().contains(&"account-unquarantined"));
    assert_eq!(h.state(), before);
    // The still-recorded quarantine keeps 2 out of the dry-run plan.
    assert_eq!(outcome, TickOutcome::Blocked);
}

#[test]
fn already_active_result_is_noop() {
    let h = EngineHarness::standard();
    h.engine.hooks.set_switch(Some(Arc::new(|_, _| {
        Ok(Some(json!({"switched": false, "reason": "already-active"})))
    })));
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(50.0)),
    ]);
    assert_eq!(outcome, TickOutcome::NoAction);
    assert!(!h.state().contains_key("lastSwitchAt"));
}

// -- TestEventsShape ------------------------------------------------------------------

#[test]
fn every_event_has_envelope() {
    let h = EngineHarness::standard();
    h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(50.0)),
    ]);
    assert!(!h.events().is_empty());
    for event in h.events() {
        let payload = event.to_json();
        assert_eq!(payload["schemaVersion"], 1);
        assert_eq!(payload["event"], event.kind_name());
        assert!(payload["ts"].as_str().unwrap().ends_with('Z'));
    }
}

#[test]
fn switch_event_refs_match_account_ref_shape() {
    let h = EngineHarness::standard();
    h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(50.0)),
    ]);
    let switch = h
        .events()
        .into_iter()
        .find(|e| e.kind_name() == "switch")
        .unwrap();
    let payload = switch.to_json();
    assert_eq!(
        payload["from"],
        json!({"number": 1, "email": "a@example.com"})
    );
    assert_eq!(
        payload["to"],
        json!({"number": 2, "email": "b@example.com"})
    );
}

fn poll(h: &EngineHarness) -> AutoSwitchEvent {
    h.events()
        .into_iter()
        .find(|e| e.kind_name() == "poll")
        .unwrap()
}

#[test]
fn poll_event_human_line() {
    let h = EngineHarness::standard();
    h.tick_with_usage(&[("1", U::pct(42.0)), ("2", U::pct(10.0)), ("3", U::None)]);
    let line = poll(&h).human();
    assert!(
        line.contains("Account-1") && line.contains("42% used"),
        "{line}"
    );
    // Others show per-window pcts, not just the ambiguous binding pct.
    assert!(line.contains("#2: 5h 10% · 7d 0%"), "{line}");
    assert!(line.contains("#3: ?"), "{line}");
}

#[test]
fn poll_event_windows_match_the_decision_set() {
    // Scoped windows appear only when configured.
    let usage = [
        ("1", U::pct(42.0)),
        (
            "2",
            U::val(json!({
                "five_hour": {"pct": 3.0},
                "seven_day": {"pct": 89.0},
                "scoped": [{"name": "Fable", "pct": 21.0}],
            })),
        ),
    ];
    let build = |model: Option<&str>| {
        let h = EngineHarness::with(|s| s.model = model.map(Into::into));
        h.seed(1, "a@example.com");
        h.seed(2, "b@example.com");
        h.make_live("a@example.com", 1);
        h
    };
    let plain = build(None);
    plain.tick_with_usage(&usage);
    let p = poll(&plain);
    assert!(p.human().contains("#2: 5h 3% · 7d 89%"));
    assert!(!p.human().contains("Fable"));
    assert_eq!(
        p.to_json()["windowsPct"]["2"],
        json!({"5h": 3.0, "7d": 89.0})
    );

    let modeled = build(Some("Fable"));
    modeled.tick_with_usage(&usage);
    let p = poll(&modeled);
    assert!(p.human().contains("#2: 5h 3% · 7d 89% · Fable 21%"));
    assert_eq!(
        p.to_json()["windowsPct"]["2"],
        json!({"5h": 3.0, "7d": 89.0, "Fable": 21.0})
    );
}

// -- TestRunLoop ----------------------------------------------------------------------
// Python patches `engine.tick` and `engine._wake.wait`; here a tick reads
// scripted entries (or fails) and the wait hook stands in for the sleep.

fn ticks(h: &EngineHarness) -> usize {
    h.events()
        .iter()
        .filter(|e| matches!(e.kind_name(), "poll" | "error"))
        .count()
}

/// Stop the loop after `n` waits.
fn stop_after_waits(h: &EngineHarness, n: usize) -> Arc<Mutex<Vec<f64>>> {
    let delays = Arc::new(Mutex::new(Vec::new()));
    let seen = delays.clone();
    h.engine.hooks.set_wait(Some(Arc::new(move |engine, delay| {
        let mut d = seen.lock().unwrap();
        d.push(delay);
        if d.len() >= n {
            engine.stop();
        }
    })));
    delays
}

#[test]
fn loop_ticks_until_stopped() {
    let h = EngineHarness::standard();
    h.serve_entries(BTreeMap::new());
    stop_after_waits(&h, 2);
    assert_eq!(h.engine.run_loop(), 0);
    assert_eq!(ticks(&h), 2);
}

#[test]
fn loop_logs_settings_keys_nothing_reads_once() {
    testlog::capture();
    let h = EngineHarness::standard();
    std::fs::write(
        crate::settings::settings_path(&h.sw.backup_dir),
        json!({"autoswitch": {"threshold": 98.0, "hysteresisPCT": 5}}).to_string(),
    )
    .unwrap();
    h.serve_entries(BTreeMap::new());
    stop_after_waits(&h, 3);
    assert_eq!(h.engine.run_loop(), 0);
    assert_eq!(ticks(&h), 3);
    let warned: Vec<String> = testlog::at(log::Level::Warn)
        .into_iter()
        .filter(|m| m.starts_with("settings.json:"))
        .collect();
    assert_eq!(
        warned,
        vec![
            "settings.json: 'autoswitch.hysteresisPCT' is not a key this version reads, so it \
             has no effect; did you mean autoswitch.hysteresisPct?"
        ]
    );
}

#[test]
fn loop_survives_a_failing_tick() {
    let h = EngineHarness::standard();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    h.engine.hooks.set_entries(Some(Arc::new(move |_, _, _| {
        if c.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(Error::Switch("boom".into()))
        } else {
            Ok(BTreeMap::new())
        }
    })));
    stop_after_waits(&h, 2);
    h.engine.run_loop();
    assert_eq!(ticks(&h), 2);
    assert!(h.events().iter().any(|e| matches!(
        &e.kind,
        EventKind::Error { message, .. } if message == "boom"
    )));
}

#[test]
fn stop_before_start_is_not_lost() {
    // A stop issued before the loop starts: it exits without a tick.
    let h = EngineHarness::standard();
    h.engine.stop();
    assert_eq!(h.engine.run_loop(), 0);
    assert!(h.events().is_empty());
}

#[test]
fn wake_during_tick_cuts_the_following_sleep_short() {
    // No wait hook: were the wake cleared after the wait, the wake fired
    // during tick 1 would be lost and the loop would block on the real 60 s
    // sleep, caught by the watchdog below.
    let h = EngineHarness::standard();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    // Each tick fails at its first store read; `next_delay` reads it once
    // more, so reads 1 and 3 are ticks 1 and 2.
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |engine, _, _| {
            match c.fetch_add(1, Ordering::SeqCst) {
                0 => engine.wake(), // e.g. apply_threshold landed mid-tick
                2 => engine.stop(),
                _ => {}
            }
            Err(Error::Switch("no store".into()))
        })));
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let finished = std::thread::scope(|s| {
        s.spawn(|| {
            h.engine.run_loop();
            let _ = done_tx.send(());
        });
        let finished = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .is_ok();
        h.engine.stop(); // unblock a failing loop before asserting
        finished
    });
    assert!(finished);
    assert_eq!(ticks(&h), 2);
}

#[test]
fn blocked_with_reset_rechecks_at_exhausted_cadence() {
    let h = EngineHarness::standard();
    h.engine.runtime().sleep_until_ts = Some(h.now() + 1800.0);
    assert_eq!(
        h.engine.next_delay(TickOutcome::Blocked),
        poll_policy::EXHAUSTED_INTERVAL_S
    );
}

#[test]
fn blocked_exhausted_without_reset_uses_fallback() {
    let h = EngineHarness::standard();
    {
        let mut rt = h.engine.runtime();
        rt.sleep_until_ts = None;
        rt.blocked_wait_long = true;
    }
    assert_eq!(h.engine.next_delay(TickOutcome::Blocked), 300.0);
}

#[test]
fn blocked_on_resolvable_condition_keeps_normal_cadence() {
    let h = EngineHarness::standard();
    {
        let mut rt = h.engine.runtime();
        rt.sleep_until_ts = None;
        rt.blocked_wait_long = false;
    }
    let delay = h.engine.next_delay(TickOutcome::Blocked);
    assert!((0.9 * 60.0..=1.1 * 60.0).contains(&delay), "{delay}");
}

#[test]
fn normal_delay_is_jittered_interval() {
    let h = EngineHarness::standard();
    let delay = h.engine.next_delay(TickOutcome::NoAction);
    assert!((0.9 * 60.0..=1.1 * 60.0).contains(&delay), "{delay}");
}

#[test]
fn sleep_cap() {
    let h = EngineHarness::standard();
    h.engine.runtime().sleep_until_ts = Some(h.now() + 50.0 * 3600.0);
    assert_eq!(
        h.engine.next_delay(TickOutcome::Blocked),
        poll_policy::EXHAUSTED_INTERVAL_S
    );
}

// -- TestLoopObeysThePollPlan -------------------------------------------------------
// The planner tightens the active row to URGENT_INTERVAL_S near the line; a
// loop sleeping `interval_seconds` would run that plan late (measured: due
// 112 s ago with minutes of sleep left).

/// The real store's entries, with the active row due in `due_in` seconds.
fn plan(h: &EngineHarness, due_in: f64) {
    let num = h.sw.current_account_number().unwrap().unwrap();
    h.engine
        .hooks
        .set_entries(Some(Arc::new(move |engine, fetch, scheduled| {
            let mut entries = engine.switcher.usage_entries_by_account(fetch, scheduled)?;
            let now = engine.now();
            entries.entry(num.clone()).or_default().next_poll_at = Some(now + due_in);
            Ok(entries)
        })));
}

#[test]
fn sleep_is_cut_to_the_rows_next_poll() {
    let mut h = EngineHarness::standard();
    h.reconfigure(|s| s.interval_seconds = 360.0);
    plan(&h, 60.0);
    assert_eq!(h.engine.next_delay(TickOutcome::NoAction), 60.0);
}

#[test]
fn never_sleeps_below_the_planners_own_floor() {
    // An overdue row must not spin: the floor is the rate budget.
    let mut h = EngineHarness::standard();
    h.reconfigure(|s| s.interval_seconds = 360.0);
    plan(&h, -500.0);
    assert_eq!(
        h.engine.next_delay(TickOutcome::NoAction),
        poll_policy::URGENT_INTERVAL_S
    );
}

#[test]
fn a_relaxed_plan_never_lengthens_the_sleep() {
    let mut h = EngineHarness::standard();
    h.reconfigure(|s| s.interval_seconds = 60.0);
    plan(&h, 3600.0);
    assert!(h.engine.next_delay(TickOutcome::NoAction) <= 1.1 * 60.0);
}

#[test]
fn a_store_failure_leaves_the_cadence_alone() {
    let h = EngineHarness::standard();
    h.engine.hooks.set_entries(Some(Arc::new(|_, _, _| {
        Err(Error::Switch("store unreadable".into()))
    })));
    let delay = h.engine.next_delay(TickOutcome::NoAction);
    assert!((0.9 * 60.0..=1.1 * 60.0).contains(&delay), "{delay}");
}

// -- TestSessionThreshold -------------------------------------------------------------
// apply_threshold(): a frontend's session-only, mid-run override.

#[test]
fn apply_threshold_retargets_trigger_and_poll_pin() {
    let h = EngineHarness::standard();
    h.engine.apply_threshold(72.0);
    assert_eq!(h.engine.settings().threshold, 72.0);
    // Poll planning follows the new value immediately.
    assert_eq!(
        h.sw.poll_policy_inputs(),
        PollInputs {
            threshold: 72.0,
            weekly_threshold: None,
            models: vec![],
        }
    );
    // And the next tick decides with it: 80% >= 72 switches.
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(80.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(10.0)),
    ]);
    assert_eq!(outcome, TickOutcome::Switched);
}

#[test]
fn clear_poll_policy_inputs_unpins() {
    let h = EngineHarness::standard();
    h.engine.apply_threshold(72.0);
    h.sw.clear_poll_policy_inputs();
    // Back to the settings file's (default) line.
    assert_eq!(h.sw.poll_policy_inputs().threshold, 90.0);
}

fn collect_fetch_sets(h: &EngineHarness, threshold: f64) -> Vec<Option<BTreeSet<String>>> {
    let now = h.now();
    let served: BTreeMap<String, UsageEntry> = ["1", "2", "3"]
        .iter()
        .map(|n| {
            let pct = if *n == "1" { 80.0 } else { 10.0 };
            ((*n).to_owned(), entry_for(&U::pct(pct), now))
        })
        .collect();
    let calls = h.serve_entries(served);
    let rt = h.engine.runtime().clone();
    h.engine
        .collect_scheduled_usage(&rt, "1", &BTreeSet::new(), Some(threshold), None)
        .unwrap();
    calls.lock().unwrap().clone()
}

#[test]
fn collect_escalates_on_the_tick_snapshot_threshold() {
    // Escalation keys on the threshold the tick captured (settings stay at 90).
    let h = EngineHarness::standard();
    let all: BTreeSet<String> = ["1", "2", "3"].iter().map(|s| (*s).to_owned()).collect();
    assert!(collect_fetch_sets(&h, 90.0).contains(&Some(all.clone())));
    assert!(!collect_fetch_sets(&h, 99.9).contains(&Some(all)));
}

// -- TestPctLabel -------------------------------------------------------------------

#[test]
fn whole_numbers_drop_the_decimal() {
    assert_eq!(pct_label(90.0), "90");
}

#[test]
fn fractional_threshold_keeps_one_decimal() {
    // .0f would render the valid maximum 99.9 as a lying "100".
    assert_eq!(pct_label(99.9), "99.9");
}

#[test]
fn configured_precision_is_preserved() {
    assert_eq!(pct_label(85.55), "85.55");
    assert_eq!(pct_label(85.555555), "85.555555");
}

#[test]
fn float_noise_is_absorbed() {
    assert_eq!(pct_label(100.0 - 37.4), "62.6");
    assert_eq!(pct_label(99.85000000000001), "99.85");
}

#[test]
fn poll_event_shows_fractional_threshold() {
    let poll = AutoSwitchEvent {
        ts: "2026-01-01T00:00:00Z".into(),
        kind: EventKind::Poll {
            active: Some(json!({"number": 1, "email": "a@example.com"})),
            headroom: [("1".to_owned(), Some(40.0))].into(),
            threshold: 99.9,
            fetch_errors: BTreeMap::new(),
            windows: BTreeMap::new(),
            weekly_threshold: None,
        },
    };
    assert!(poll.human().contains("switch at 99.9%"));
}

#[test]
fn below_threshold_detail_shows_fractional_threshold() {
    let h = EngineHarness::with(|s| s.threshold = 99.9);
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    h.tick_with_usage(&[("1", U::pct(50.0)), ("2", U::pct(10.0))]);
    assert_eq!(no_switch_details(&h), vec!["5h 50% < 99.9%"]);
}

#[test]
fn below_threshold_detail_never_shows_impossible_comparison() {
    // 99.85 under 99.9: .0f used to render "100% < 99.9%".
    let h = EngineHarness::with(|s| s.threshold = 99.9);
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.make_live("a@example.com", 1);
    h.tick_with_usage(&[("1", U::pct(99.85)), ("2", U::pct(10.0))]);
    assert_eq!(no_switch_details(&h), vec!["5h 99.85% < 99.9%"]);
}

// -- TestTokenIdentity -------------------------------------------------------------
// The token endpoint's free identity: uuid backfill and the identity-conflict
// detector.

const FRESH_EXPIRY: i64 = 99_999_999_999_000;

fn expired_slot_2(h: &EngineHarness) {
    write_creds(h, "2", "b@example.com", &creds("sk-2", "rt-2", Some(0)));
}

fn fresh_2() -> String {
    creds("sk-2f", "rt-2f", Some(FRESH_EXPIRY))
}

#[test]
fn uuid_backfill_from_token_account_on_freshen() {
    let h = EngineHarness::standard();
    h.set_record(2, "uuid", json!(""));
    expired_slot_2(&h);
    refresh_with(
        &h,
        refreshed(&fresh_2(), identity("uuid-2-real", "b@example.com", "")),
    );
    let status = h.engine.freshen_target("2", "b@example.com").unwrap();
    assert_eq!(status, "ok");
    assert_eq!(h.base.record("2")["uuid"], "uuid-2-real");
}

#[test]
fn conflicting_token_identity_returns_identity_conflict() {
    // Not a viable target, but the rotated generation is still persisted.
    let h = EngineHarness::standard();
    expired_slot_2(&h);
    refresh_with(
        &h,
        refreshed(
            &fresh_2(),
            identity("uuid-somebody-else", "z@example.com", ""),
        ),
    );
    let status = h.engine.freshen_target("2", "b@example.com").unwrap();
    assert_eq!(status, "identity-conflict");
    assert_eq!(
        h.sw.read_account_credentials("2", "b@example.com"),
        fresh_2()
    );
}

/// Refresh only slot 2's `rt` through `outcome`; any other credential
/// refreshes to itself.
fn refresh_slot_2(h: &EngineHarness, rt: &'static str, outcome: RefreshOutcome) {
    h.sw.hooks.set_refresh(Arc::new(move |c: &str| {
        let v: Value = serde_json::from_str(c).unwrap();
        if v["claudeAiOauth"]["refreshToken"] == rt {
            outcome.clone()
        } else {
            refreshed(c, None)
        }
    }));
}

#[test]
fn identity_conflict_quarantines_instead_of_activating() {
    let h = EngineHarness::standard();
    expired_slot_2(&h);
    refresh_slot_2(
        &h,
        "rt-2",
        refreshed(
            &fresh_2(),
            identity("uuid-somebody-else", "z@example.com", ""),
        ),
    );
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(80.0)),
    ]);
    assert!(h.kinds().contains(&"account-quarantined"));
    assert_eq!(h.state()["quarantine"]["2"]["reason"], "identity-conflict");
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn dead_slot_quarantined_even_with_safety_copy_present() {
    // No automatic promotion: a dead slot is quarantined outright; safety
    // copies are forensic material.
    let h = EngineHarness::standard();
    let mut context = Map::new();
    context.insert(
        "resolvedIdentity".into(),
        json!({"uuid": "uuid-2", "email": "b@example.com", "organizationUuid": ""}),
    );
    h.sw.write_unclaimed_credential(
        &creds("sk-2-successor", "rt-2-successor", Some(FRESH_EXPIRY)),
        context,
    )
    .unwrap();
    write_creds(
        &h,
        "2",
        "b@example.com",
        &creds("sk-2-dead", "rt-2-dead", Some(0)),
    );
    refresh_slot_2(&h, "rt-2-dead", RefreshOutcome::failed("invalid_grant"));
    let outcome = h.tick_with_usage(&[
        ("1", U::pct(95.0)),
        ("2", U::pct(10.0)),
        ("3", U::pct(80.0)),
    ]);
    assert_eq!(h.state()["quarantine"]["2"]["reason"], "invalid_grant");
    assert_eq!(h.sw.list_unclaimed_credentials().len(), 1);
    assert_eq!(outcome, TickOutcome::Switched);
    assert_eq!(h.active_number(), Some(3));
}

#[test]
fn same_uuid_different_org_is_identity_conflict() {
    let h = EngineHarness::standard();
    h.set_record(2, "organizationUuid", json!("org-2"));
    expired_slot_2(&h);
    refresh_with(
        &h,
        refreshed(&fresh_2(), identity("uuid-2", "b@example.com", "org-other")),
    );
    assert_eq!(
        h.engine.freshen_target("2", "b@example.com").unwrap(),
        "identity-conflict"
    );
}

#[test]
fn missing_token_identity_never_breaks_freshen() {
    // Python feeds a malformed identity (a non-string uuid); `Identity` is
    // typed, so the token parser drops such data and the engine sees none.
    let h = EngineHarness::standard();
    expired_slot_2(&h);
    refresh_with(&h, refreshed(&fresh_2(), None));
    assert_eq!(h.engine.freshen_target("2", "b@example.com").unwrap(), "ok");
    assert_eq!(
        h.sw.read_account_credentials("2", "b@example.com"),
        fresh_2()
    );
}

#[test]
fn blank_uuid_slot_with_org_conflict_quarantines_not_backfills() {
    // Org is checked before the blank-uuid backfill: backfilling a wrong-org
    // credential's uuid would stick a foreign identity on the slot.
    let h = EngineHarness::standard();
    h.set_record(2, "uuid", json!(""));
    h.set_record(2, "organizationUuid", json!("org-A"));
    expired_slot_2(&h);
    refresh_with(
        &h,
        refreshed(&fresh_2(), identity("uuid-real", "z@example.com", "org-B")),
    );
    assert_eq!(
        h.engine.freshen_target("2", "b@example.com").unwrap(),
        "identity-conflict"
    );
    assert_eq!(h.base.record("2")["uuid"], "");
    assert_eq!(
        h.sw.read_account_credentials("2", "b@example.com"),
        fresh_2()
    );
}
