//! Ports `tests/test_subscription.py` through its store tests. The collector,
//! `--json`, list and TUI tests stay with the switcher, `json_output` and
//! printer modules they exercise.

use std::sync::Arc;
use std::time::UNIX_EPOCH;

use serde_json::json;

use super::*;
use crate::Platform;
use crate::clock::{Clock, FakeClock};
use crate::http::fake::{FakeServer, Reply};

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

fn active_max() -> Value {
    json!({
        "tier": "default_claude_max_20x",
        "billingType": "stripe_subscription",
        "subscriptionStatus": "active",
        "planDisplayName": null,
    })
}

/// Cancelled but still inside the paid period: indistinguishable from
/// `active_max`, which is why renewal is not shown.
fn cancelled_in_period() -> Value {
    active_max()
}

fn lapsed() -> Value {
    json!({
        "tier": "default_claude_ai",
        "billingType": "none",
        "subscriptionStatus": "canceled",
        "planDisplayName": null,
    })
}

fn team() -> Value {
    json!({
        "tier": "default_claude_max_5x",
        "organizationType": "claude_team",
        "billingType": "stripe_subscription",
        "subscriptionStatus": "active",
        "planDisplayName": null,
    })
}

/// Measured on an Enterprise seat (2026-11-07): no plan name.
fn enterprise() -> Value {
    json!({
        "tier": "default_claude_zero",
        "organizationType": "claude_enterprise",
        "billingType": "stripe_subscription_contracted",
        "subscriptionStatus": "active",
        "planDisplayName": null,
    })
}

/// A plan stored before the name was kept: no key at all.
fn unnamed() -> Value {
    json!({"tier": "default_claude_max_5x"})
}

/// Ultra shares the Max 20x tier string; only the plan name separates it.
fn ultra() -> Value {
    json!({
        "tier": "default_claude_max_20x",
        "organizationType": "claude_max",
        "planDisplayName": "Ultra",
    })
}

fn label(plan: Value) -> Option<String> {
    plan_label(Some(&obj(plan)))
}

fn expired(plan: Value) -> bool {
    is_expired(Some(&obj(plan)))
}

struct Fx {
    _tmp: tempfile::TempDir,
    env: Env,
    clock: Arc<FakeClock>,
}

fn fx_at(now: f64) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::at(UNIX_EPOCH + Duration::from_secs_f64(now)));
    let env = Env::sandbox(tmp.path(), Platform::Linux).with_clock(clock.clone());
    Fx {
        _tmp: tmp,
        env,
        clock,
    }
}

fn fx() -> Fx {
    fx_at(1_000.0)
}

impl Fx {
    fn store(&self) -> PlanStore {
        PlanStore::new(&self.env, &self.env.home.join("p.json"))
    }

    fn fetch(&self, server: &FakeServer) -> PlanFetch {
        let url = format!("{}/api/oauth/profile", server.origin);
        fetch_plan_at(&self.env, &url, "tok", Duration::from_millis(400))
    }
}

fn updates(items: Vec<(&str, Value)>) -> Map<String, Value> {
    items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

// --- fetch_plan --------------------------------------------------------------

fn serving(payload: Value) -> FakeServer {
    FakeServer::start(move |_| Reply::json(200, &payload))
}

#[test]
fn keeps_the_four_plan_fields_in_camel_case() {
    let f = fx();
    let server = serving(json!({
        "account": {"uuid": "u", "email": "e@x"},
        "organization": {
            "rate_limit_tier": "default_claude_max_5x",
            "organization_type": "claude_team",
            "billing_type": "stripe_subscription",
            "subscription_status": "active",
            "name": "not kept",
            "uuid": "o",
        },
    }));
    let result = f.fetch(&server);
    assert_eq!(result.plan, Some(obj(team())));
    assert_eq!(
        (
            result.account_uuid.as_str(),
            result.organization_uuid.as_str()
        ),
        ("u", "o")
    );
    let req = &server.requests()[0];
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, "/api/oauth/profile");
    assert_eq!(req.header("Authorization"), Some("Bearer tok"));
    assert_eq!(req.header("User-Agent"), Some("claude-swap/1.0"));
}

#[test]
fn keeps_the_plan_display_name() {
    let f = fx();
    let server = serving(json!({"organization": {
        "rate_limit_tier": "default_claude_max_20x",
        "organization_type": "claude_max",
        "plan_display_name": "Ultra",
    }}));
    assert_eq!(f.fetch(&server).plan, Some(obj(ultra())));
}

#[test]
fn no_tier_is_no_answer() {
    let f = fx();
    let server = serving(json!({"organization": {"billing_type": "stripe_subscription"}}));
    assert_eq!(f.fetch(&server).plan, None);
}

#[test]
fn empty_tier_is_no_answer() {
    let f = fx();
    let server = serving(json!({"organization": {"rate_limit_tier": ""}}));
    assert_eq!(f.fetch(&server).plan, None);
}

#[test]
fn non_string_fields_are_dropped_not_kept() {
    let f = fx();
    let server = serving(json!({"organization": {
        "rate_limit_tier": "default_claude_ai",
        "subscription_status": null,
        "billing_type": 3,
        "plan_display_name": "",
    }}));
    assert_eq!(
        f.fetch(&server).plan,
        Some(obj(
            json!({"tier": "default_claude_ai", "planDisplayName": null})
        ))
    );
}

#[test]
fn any_transport_failure_is_none() {
    let f = fx();
    for reply in [
        Reply::raw(401, b"Unauthorized"),
        Reply::Hangup,
        Reply::Stall(Duration::from_secs(2)),
    ] {
        let server = FakeServer::start(move |_| reply.clone());
        let result = f.fetch(&server);
        assert_eq!(result.plan, None);
        assert_eq!(result.retry_after_s, None);
    }
    // Nothing listening.
    let url = "http://127.0.0.1:9/api/oauth/profile";
    assert_eq!(
        fetch_plan_at(&f.env, url, "tok", Duration::from_millis(400)).plan,
        None
    );
}

#[test]
fn retry_after_is_carried_out_of_a_429() {
    let f = fx();
    let server = FakeServer::start(|_| Reply::with_headers(429, [("Retry-After", "3600")], b"{}"));
    let result = f.fetch(&server);
    assert_eq!(result.plan, None);
    assert_eq!(result.retry_after_s, Some(3600.0));
}

#[test]
fn malformed_body_is_none() {
    let f = fx();
    let server = FakeServer::start(|_| Reply::raw(200, b"not json"));
    assert_eq!(f.fetch(&server).plan, None);
}

#[test]
fn non_dict_organization_is_none() {
    let f = fx();
    let server = serving(json!({"organization": []}));
    assert_eq!(f.fetch(&server).plan, None);
}

#[test]
fn the_production_endpoint_is_never_reached_from_a_sandbox() {
    let f = fx();
    assert_eq!(
        fetch_plan(&f.env, "tok", FETCH_TIMEOUT),
        PlanFetch::default()
    );
}

// --- label and expiry --------------------------------------------------------

#[test]
fn organization_wins_over_the_seat_tier() {
    for (plan, want) in [(team(), "Team"), (enterprise(), "Enterprise")] {
        assert_eq!(label(plan.clone()).as_deref(), Some(want));
        let mut named = plan;
        named["planDisplayName"] = json!("Ultra");
        assert_eq!(label(named).as_deref(), Some(want));
    }
}

#[test]
fn server_name_wins_unless_the_table_is_more_precise() {
    for (tier, name, want) in [
        (json!("default_claude_max_20x"), json!("Ultra"), "Ultra"),
        (json!("default_claude_max_20x"), json!(""), "Max 20x"),
        (json!("default_claude_max_20x"), Value::Null, "Max 20x"),
        (json!("default_claude_max_5x"), json!("Max"), "Max 5x"),
        (json!("default_claude_max_5x"), json!(""), "Max 5x"),
        (json!("default_claude_pro"), json!("Pro"), "Pro"),
        (Value::Null, json!("Ultra"), "Ultra"),
    ] {
        let mut plan = ultra();
        plan["tier"] = tier.clone();
        plan["planDisplayName"] = name.clone();
        assert_eq!(label(plan).as_deref(), Some(want), "{tier} {name}");
    }
}

#[test]
fn pro_organization_wins_over_the_default_tier() {
    let plan = json!({
        "tier": "default_claude_ai",
        "organizationType": "claude_pro",
        "billingType": "apple_subscription",
    });
    assert_eq!(label(plan).as_deref(), Some("Pro"));
}

#[test]
fn pro_organization_does_not_mask_a_lapse() {
    assert!(expired(json!({
        "tier": "default_claude_ai",
        "organizationType": "claude_pro",
        "subscriptionStatus": "canceled",
    })));
}

#[test]
fn observed_tiers() {
    for (tier, want) in [
        ("default_claude_ai", "Free"),
        ("default_claude_max_5x", "Max 5x"),
        ("default_claude_max_20x", "Max 20x"),
    ] {
        assert_eq!(label(json!({"tier": tier})).as_deref(), Some(want));
    }
}

#[test]
fn unobserved_tier_shows_raw_rather_than_a_guess() {
    assert_eq!(
        label(json!({"tier": "default_claude_pro"})).as_deref(),
        Some("default_claude_pro")
    );
}

#[test]
fn unknown_organization_type_falls_through_to_the_tier() {
    let plan = json!({"tier": "default_claude_max_20x", "organizationType": "claude_max"});
    assert_eq!(label(plan).as_deref(), Some("Max 20x"));
}

#[test]
fn no_plan_no_label() {
    assert_eq!(plan_label(None), None);
    assert_eq!(plan_label(Some(&Map::new())), None);
}

#[test]
fn active_max_is_not_expired() {
    assert!(!expired(active_max()));
}

#[test]
fn cancelled_still_in_period_is_not_expired() {
    assert!(!expired(cancelled_in_period()));
}

#[test]
fn lapsed_is_expired() {
    assert!(expired(lapsed()));
}

#[test]
fn canceled_on_a_paid_tier_is_not_enough() {
    assert!(!expired(json!({
        "tier": "default_claude_max_20x",
        "subscriptionStatus": "canceled",
    })));
}

#[test]
fn free_tier_while_active_is_not_enough() {
    assert!(!expired(json!({
        "tier": "default_claude_ai",
        "subscriptionStatus": "active",
    })));
}

#[test]
fn no_plan_is_not_expired() {
    assert!(!is_expired(None));
}

// --- records, due, tokens ----------------------------------------------------

fn record(plan: Value, fetched_at: f64) -> Value {
    json!({"plan": plan, "fetchedAt": fetched_at})
}

#[test]
fn missing_is_due() {
    assert!(is_due(None, 1000.0));
}

#[test]
fn fresh_is_due_only_when_the_name_key_is_missing() {
    for (plan, due) in [(team(), false), (unnamed(), true)] {
        assert_eq!(is_due(Some(&record(plan, 1000.0)), 1060.0), due);
    }
}

#[test]
fn due_at_ttl() {
    assert!(is_due(Some(&record(team(), 1000.0)), 1000.0 + PLAN_TTL_S));
}

#[test]
fn future_stamp_is_clock_skew_and_due() {
    assert!(is_due(Some(&record(team(), 5000.0)), 1000.0));
}

#[test]
fn malformed_record_is_invalid_and_due() {
    for r in [
        json!({"plan": team()}),
        json!({"fetchedAt": 1.0}),
        json!({"plan": {"label": "no tier"}, "fetchedAt": 1.0}),
        json!({"plan": team(), "fetchedAt": true}),
        json!("not a dict"),
    ] {
        assert!(!valid_record(&r), "{r}");
        assert!(is_due(Some(&r), 1000.0), "{r}");
    }
}

#[test]
fn a_live_retry_holds_an_overdue_record() {
    for plan in [team(), unnamed()] {
        let r = json!({"plan": plan, "fetchedAt": 0.0, "retryAt": 2000.0});
        assert!(!is_due(Some(&r), 1000.0));
    }
}

#[test]
fn a_passed_retry_does_not_hold_it() {
    let now = PLAN_TTL_S + 1000.0;
    let r = json!({"plan": team(), "fetchedAt": 0.0, "retryAt": now - 1.0});
    assert!(is_due(Some(&r), now));
}

#[test]
fn an_impossibly_distant_retry_is_skew() {
    let now = PLAN_TTL_S + 1000.0;
    let r = json!({"plan": team(), "fetchedAt": 0.0, "retryAt": 1e12});
    assert!(is_due(Some(&r), now));
}

#[test]
fn identity_key_separates_organizations() {
    assert_ne!(
        identity_key("a@x", Some("org-1")),
        identity_key("a@x", Some("org-2"))
    );
    assert_eq!(identity_key("a@x", None), "a@x\n");
}

#[test]
fn next_retry_is_floored_and_capped() {
    assert_eq!(next_retry_at(100.0, None), 100.0 + FAILURE_RETRY_S);
    assert_eq!(next_retry_at(100.0, Some(0.0)), 100.0 + FAILURE_RETRY_S);
    assert_eq!(next_retry_at(100.0, Some(3600.0)), 3700.0);
    assert_eq!(next_retry_at(100.0, Some(1e9)), 100.0 + MAX_RETRY_S);
}

#[test]
fn every_recorded_uuid_must_match() {
    let fetched = PlanFetch {
        plan: Some(obj(team())),
        account_uuid: "a".into(),
        organization_uuid: "o".into(),
        retry_after_s: None,
    };
    for (uuid, org, want) in [
        ("a", "o", true),
        ("a", "", true),
        ("", "o", true),
        ("x", "o", false),
        ("a", "x", false),
        ("", "", false),
    ] {
        assert_eq!(matches_slot(&fetched, uuid, org), want, "{uuid} {org}");
    }
}

#[test]
fn a_recorded_uuid_the_response_lacks_does_not_match() {
    let fetched = PlanFetch {
        plan: Some(obj(team())),
        organization_uuid: "o".into(),
        ..Default::default()
    };
    assert!(!matches_slot(&fetched, "a", "o"));
}

fn creds(token: Option<&str>, expires_ms: Option<i64>) -> String {
    let mut blob = Map::new();
    if let Some(t) = token {
        blob.insert("accessToken".into(), json!(t));
    }
    if let Some(e) = expires_ms {
        blob.insert("expiresAt".into(), json!(e));
    }
    json!({"claudeAiOauth": blob}).to_string()
}

#[test]
fn usable_access_token_cases() {
    let f = fx_at(1_767_225_600.0);
    let now = f.clock.now();
    let now_ms = 1_767_225_600_000i64;
    let future = Some(now_ms + 3_600_000);
    let past = Some(now_ms - 3_600_000);
    assert_eq!(
        usable_access_token(Some(&creds(Some("t"), future)), now).as_deref(),
        Some("t")
    );
    assert_eq!(
        usable_access_token(Some(&creds(Some("t"), past)), now),
        None
    );
    assert_eq!(usable_access_token(Some(&creds(None, future)), now), None);
    for garbage in [None, Some(""), Some("not json"), Some("{}")] {
        assert_eq!(usable_access_token(garbage, now), None);
    }
}

// --- store -------------------------------------------------------------------

#[test]
fn store_round_trip() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![("k", record(team(), 1.0))]))
        .unwrap();
    assert_eq!(store.load(), updates(vec![("k", record(team(), 1.0))]));
}

#[test]
fn save_merges_with_another_writer() {
    let f = fx();
    let (first, second) = (f.store(), f.store());
    first
        .save(&updates(vec![("a", record(team(), 1.0))]))
        .unwrap();
    second
        .save(&updates(vec![("b", record(lapsed(), 2.0))]))
        .unwrap();
    let loaded: Vec<String> = first.load().keys().cloned().collect();
    assert_eq!(loaded, ["a", "b"]);
}

#[test]
fn an_older_answer_cannot_replace_a_newer_plan() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![("k", record(lapsed(), 200.0))]))
        .unwrap();
    store
        .save(&updates(vec![("k", record(active_max(), 100.0))]))
        .unwrap();
    assert_eq!(store.load()["k"]["plan"], lapsed());
}

#[test]
fn an_older_failure_cannot_back_off_a_newer_reading() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![("k", record(team(), 200.0))]))
        .unwrap();
    store
        .save(&updates(vec![(
            "k",
            json!({"retryAt": 900.0, "attemptedAt": 100.0}),
        )]))
        .unwrap();
    assert!(store.load()["k"].get("retryAt").is_none());
}

#[test]
fn a_failure_keeps_the_plan_it_failed_to_replace() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![("k", record(team(), 100.0))]))
        .unwrap();
    store
        .save(&updates(vec![(
            "k",
            json!({"retryAt": 900.0, "attemptedAt": 200.0}),
        )]))
        .unwrap();
    let r = &store.load()["k"];
    assert_eq!(r["plan"], team());
    assert_eq!(r["fetchedAt"], 100.0);
    assert_eq!(r["retryAt"], 900.0);
}

#[test]
fn a_newer_failure_keeps_its_retry_when_an_older_answer_lands() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![(
            "k",
            json!({"retryAt": 1900.0, "attemptedAt": 500.0}),
        )]))
        .unwrap();
    store
        .save(&updates(vec![("k", record(team(), 400.0))]))
        .unwrap();
    assert_eq!(
        store.load()["k"],
        json!({"plan": team(), "fetchedAt": 400.0, "retryAt": 1900.0, "attemptedAt": 500.0})
    );
}

#[test]
fn an_older_failure_cannot_shorten_a_newer_retry() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![(
            "k",
            json!({"retryAt": 3800.0, "attemptedAt": 200.0}),
        )]))
        .unwrap();
    store
        .save(&updates(vec![(
            "k",
            json!({"retryAt": 1000.0, "attemptedAt": 100.0}),
        )]))
        .unwrap();
    assert_eq!(
        store.load()["k"],
        json!({"retryAt": 3800.0, "attemptedAt": 200.0})
    );
}

#[test]
fn a_future_stamped_plan_yields_to_a_fresh_reading() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![("k", record(active_max(), 5000.0))]))
        .unwrap();
    store
        .save(&updates(vec![("k", record(lapsed(), 1000.0))]))
        .unwrap();
    assert_eq!(store.load()["k"], record(lapsed(), 1000.0));
}

#[test]
fn a_future_stamped_plan_still_takes_a_failures_backoff() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![("k", record(active_max(), 5000.0))]))
        .unwrap();
    store
        .save(&updates(vec![(
            "k",
            json!({"retryAt": 1900.0, "attemptedAt": 1000.0}),
        )]))
        .unwrap();
    let r = store.load()["k"].clone();
    assert_eq!(r["plan"], active_max());
    assert_eq!(r["retryAt"], 1900.0);
    assert!(!is_due(Some(&r), 1000.0));
}

#[test]
fn a_future_stamped_failure_does_not_hold_a_fresh_reading() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![(
            "k",
            json!({"retryAt": 9000.0, "attemptedAt": 5000.0}),
        )]))
        .unwrap();
    store
        .save(&updates(vec![("k", record(team(), 1000.0))]))
        .unwrap();
    assert_eq!(store.load()["k"], record(team(), 1000.0));
}

#[test]
fn a_record_landing_during_the_lock_wait_is_not_skew() {
    // Another writer saves a newer plan while this save waits for the lock.
    // The skew check must use a clock read under the lock, or that record
    // reads as ahead of `now` and older data overwrites it.
    let f = fx();
    let store = f.store();
    let lock_path = store.path().with_file_name("p.json.lock");
    let held = FileLock::hold(&f.env, &lock_path, Duration::ZERO).unwrap();
    let saver = {
        let store = store.clone();
        std::thread::spawn(move || {
            store
                .save(&updates(vec![("k", record(active_max(), 990.0))]))
                .unwrap()
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    atomic_write_json(
        &f.env,
        store.path(),
        &updates(vec![("k", record(lapsed(), 1005.0))]),
    )
    .unwrap();
    f.clock.advance(Duration::from_secs(10));
    drop(held);
    saver.join().unwrap();
    assert_eq!(store.load()["k"], record(lapsed(), 1005.0));
}

#[test]
fn writers_cannot_interleave_a_read_merge_write() {
    let f = fx();
    let threads: Vec<_> = (0..8)
        .map(|i| {
            let store = f.store();
            std::thread::spawn(move || {
                store
                    .save(&updates(vec![(&format!("k{i}"), record(team(), 1.0))]))
                    .unwrap()
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(f.store().load().len(), 8);
}

#[test]
fn corrupt_file_reads_as_empty() {
    let f = fx();
    let store = f.store();
    std::fs::write(store.path(), "{ not json").unwrap();
    assert!(store.load().is_empty());
}

#[test]
fn missing_file_reads_as_empty() {
    let f = fx();
    assert!(
        PlanStore::new(&f.env, &f.env.home.join("absent.json"))
            .load()
            .is_empty()
    );
}

#[test]
fn written_like_python() {
    let f = fx();
    let store = f.store();
    store
        .save(&updates(vec![("a@x\no", record(team(), 1.0))]))
        .unwrap();
    let text = std::fs::read_to_string(store.path()).unwrap();
    assert!(
        text.starts_with("{\n  \"a@x\\no\": {\n    \"plan\": {"),
        "{text}"
    );
    assert!(text.contains("\"fetchedAt\": 1.0"));
}
