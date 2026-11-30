//! Ports `tests/test_usage_store.py`.

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::json;

use super::*;
use crate::clock::{Clock, FakeClock};
use crate::poll_policy::{self, PlanInput};
use crate::{Platform, poll_policy::POST_429_MAX_INTERVAL_S};

const NO_MODELS: &[&str] = &[];
const NONE: &[&str] = &[];
/// The Python suite's fake clock start.
const START: f64 = 1_000_000.0;

type Claims = BTreeMap<String, String>;

fn ident() -> Identities {
    [
        ("1".to_owned(), ("a@x.com".to_owned(), String::new())),
        ("2".to_owned(), ("b@x.com".to_owned(), "org-2".to_owned())),
    ]
    .into_iter()
    .collect()
}

fn one(num: &str, email: &str, org: &str) -> Identities {
    [(num.to_owned(), (email.to_owned(), org.to_owned()))]
        .into_iter()
        .collect()
}

fn usage() -> Value {
    json!({"five_hour": {"pct": 25.0}, "seven_day": {"pct": 10.0}})
}

fn iso(ts: f64) -> String {
    oauth::iso_from_ts(ts).unwrap().replace("+00:00", "Z")
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn outcomes(items: Vec<(&str, FetchRecord)>) -> BTreeMap<String, FetchRecord> {
    items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

fn ok() -> FetchRecord {
    FetchRecord::success(Some(usage()))
}

fn fail(error: &str) -> FetchRecord {
    FetchRecord::failure(error, None)
}

/// `decision_value()` as a plain value: the usage, or the sentinel string.
fn decided(e: &UsageEntry) -> Option<Value> {
    e.decision_value().map(|d| match d {
        Decision::Sentinel(s) => Value::String(s.into()),
        Decision::Usage(u) => u.clone(),
    })
}

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * b.abs().max(1.0)
}

struct Fx {
    _tmp: tempfile::TempDir,
    env: Env,
    clock: Arc<FakeClock>,
    store: UsageStore,
}

fn fx() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::at(UNIX_EPOCH + Duration::from_secs_f64(START)));
    let env = Env::sandbox(tmp.path(), Platform::Linux).with_clock(clock.clone());
    let store = UsageStore::new(&env, &tmp.path().join("cache"));
    Fx {
        _tmp: tmp,
        env,
        clock,
        store,
    }
}

impl Fx {
    fn now(&self) -> f64 {
        oauth::epoch_secs(self.clock.now())
    }

    fn advance(&self, s: f64) {
        self.clock.advance(Duration::from_secs_f64(s));
    }

    /// Move the clock to `t` (never backwards).
    fn set_now(&self, t: f64) {
        let d = t - self.now();
        assert!(d >= 0.0);
        self.advance(d);
    }

    fn record(&self, items: Vec<(&str, FetchRecord)>) -> BTreeSet<String> {
        self.record_for(items, &ident(), None)
    }

    fn record_for(
        &self,
        items: Vec<(&str, FetchRecord)>,
        identities: &Identities,
        claims: Option<&Claims>,
    ) -> BTreeSet<String> {
        self.store
            .record(&outcomes(items), identities, claims, None)
            .unwrap()
    }

    fn entry(&self, num: &str) -> UsageEntry {
        self.entry_for(num, &ident())
    }

    fn entry_for(&self, num: &str, identities: &Identities) -> UsageEntry {
        self.store.entries(identities, NO_MODELS)[num].clone()
    }

    fn entries(&self) -> BTreeMap<String, UsageEntry> {
        self.store.entries(&ident(), NO_MODELS)
    }

    fn reserve(&self, nums: &[&str], respect_plans: bool) -> Claims {
        self.store
            .reserve(nums, &ident(), respect_plans, false, NONE)
            .unwrap()
    }

    fn reserve_with(
        &self,
        nums: &[&str],
        respect_plans: bool,
        repair_overslept: bool,
        struck_ok: &[&str],
    ) -> Claims {
        self.store
            .reserve(nums, &ident(), respect_plans, repair_overslept, struck_ok)
            .unwrap()
    }

    fn plan(&self, num: &str, next: Option<f64>, interval: Option<f64>) {
        let plans = [(num.to_owned(), (next, interval))].into_iter().collect();
        self.store.set_poll_plan(&plans, &ident()).unwrap();
    }

    fn adopt(&self, items: Vec<(&str, Value, f64)>, hold_s: Option<f64>) -> BTreeSet<String> {
        let readings = items
            .into_iter()
            .map(|(k, u, age)| (k.to_owned(), (u, age)))
            .collect();
        self.store.adopt(&readings, &ident(), hold_s).unwrap()
    }

    fn clear(&self, nums: &[&str], claims: Option<&Claims>) -> BTreeSet<String> {
        self.store.clear_dead_token(nums, &ident(), claims).unwrap()
    }

    fn raw(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.store.path()).unwrap()).unwrap()
    }

    fn write_raw(&self, text: &str) {
        let path = self.store.path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn keys(c: &Claims) -> BTreeSet<String> {
    c.keys().cloned().collect()
}

// --- schema ------------------------------------------------------------------

#[test]
fn empty_when_missing() {
    let f = fx();
    let e = f.entry("1");
    assert_eq!(e, UsageEntry::default());
    assert_eq!(decided(&e), None);
}

#[test]
fn versionless_legacy_snapshot_ignored() {
    let f = fx();
    f.write_raw(&json!({"timestamp": 123, "data": {"1": usage()}}).to_string());
    assert_eq!(f.entry("1").last_good, None);
}

#[test]
fn corrupt_file_ignored() {
    let f = fx();
    f.write_raw("{not json");
    assert_eq!(f.entry("1"), UsageEntry::default());
}

#[test]
fn round_trip() {
    let f = fx();
    f.record(vec![("1", ok())]);
    let raw = f.raw();
    assert_eq!(raw["schemaVersion"], 2);
    let row = &raw["accounts"]["1"];
    assert_eq!(row["email"], "a@x.com");
    assert_eq!(row["lastGood"], usage());
    assert_eq!(row["fetchedAt"].as_f64(), Some(f.now()));
    let e = f.entry("1");
    assert_eq!(e.last_good, Some(usage()));
    assert_eq!(e.age_s, Some(0.0));
    assert_eq!(decided(&e), Some(usage()));
}

#[test]
fn written_like_python_with_float_stamps() {
    let f = fx();
    f.record(vec![("1", ok())]);
    let text = std::fs::read_to_string(f.store.path()).unwrap();
    assert!(text.starts_with("{\n  \"schemaVersion\": 2,\n  \"accounts\": {"));
    assert!(text.contains("\"fetchedAt\": 1000000.0"));
    assert!(text.contains("\"claimUntil\": 0.0"));
    assert!(text.contains("\"consecutiveFailures\": 0,"));
}

// --- stale on error ----------------------------------------------------------

#[test]
fn failure_preserves_last_good() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.advance(60.0);
    f.record(vec![("1", fail("http-429"))]);
    let e = f.entry("1");
    assert_eq!(e.last_good, Some(usage()));
    assert_eq!(e.age_s, Some(60.0));
    assert_eq!(e.last_error.as_deref(), Some("http-429"));
    assert_eq!(e.consecutive_failures, 1);
    assert_eq!(decided(&e), Some(usage()));
}

#[test]
fn too_stale_is_unknown_for_decisions() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.advance(STALE_OK_S + 1.0);
    let e = f.entry("1");
    assert_eq!(decided(&e), None);
    // Display still sees the measurement and its age.
    assert_eq!(e.last_good, Some(usage()));
    assert_eq!(e.age_s, Some(STALE_OK_S + 1.0));
}

#[test]
fn success_clears_failure_state() {
    let f = fx();
    f.record(vec![("1", fail("timeout"))]);
    f.advance(5.0);
    f.record(vec![("1", ok())]);
    let e = f.entry("1");
    assert_eq!(e.consecutive_failures, 0);
    assert_eq!(e.last_error, None);
    assert_eq!(e.backoff_until, None);
    assert_eq!(decided(&e), Some(usage()));
}

#[test]
fn success_with_no_windows() {
    let f = fx();
    f.record(vec![("1", FetchRecord::success(None))]);
    let e = f.entry("1");
    assert_eq!(e.last_error, None);
    assert!(e.fetched_at.is_some());
    assert_eq!(decided(&e), None);
}

// --- extended trust ----------------------------------------------------------

#[test]
fn in_backoff_past_stale_ok_is_still_trusted() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.advance(STALE_OK_S);
    f.record(vec![("1", FetchRecord::failure("http-429", Some(480.0)))]);
    f.advance(60.0);
    let e = f.entry("1");
    assert!(e.age_s.unwrap() > STALE_OK_S);
    assert!(e.in_backoff(f.now()));
    assert!(e.trust_extended);
    assert_eq!(decided(&e), Some(usage()));
}

#[test]
fn failure_state_after_backoff_expiry_is_still_trusted() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.advance(60.0);
    f.record(vec![("1", fail("timeout"))]);
    f.advance(BACKOFF_BASE_S + STALE_OK_S);
    let e = f.entry("1");
    assert!(!e.in_backoff(f.now()));
    assert_eq!(decided(&e), Some(usage()));
}

#[test]
fn within_poll_plan_past_stale_ok_is_trusted() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.plan("1", Some(f.now() + 600.0), Some(600.0));
    f.advance(400.0);
    let e = f.entry("1");
    assert_eq!(e.consecutive_failures, 0);
    assert_eq!(decided(&e), Some(usage()));
    // Once overdue, the staleness is no longer scheduler-chosen.
    f.advance(250.0);
    assert_eq!(decided(&f.entry("1")), None);
}

#[test]
fn trust_ceiling_wins_over_non_429_failure_state() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.record(vec![("1", fail("timeout"))]);
    f.advance(TRUST_MAX_AGE_S + 1.0);
    f.record(vec![("1", fail("timeout"))]);
    let e = f.entry("1");
    assert_eq!(e.consecutive_failures, 2);
    assert_eq!(decided(&e), None);
}

/// Usage whose two windows reset `five`/`seven` seconds from now (`None`: no
/// `resets_at`).
fn usage_resetting(now: f64, five: Option<f64>, seven: Option<f64>) -> Value {
    let mut five_w = json!({"pct": 25.0});
    if let Some(a) = five {
        five_w["resets_at"] = json!(iso(now + a));
    }
    let mut seven_w = json!({"pct": 10.0});
    if let Some(a) = seven {
        seven_w["resets_at"] = json!(iso(now + a));
    }
    json!({"five_hour": five_w, "seven_day": seven_w})
}

#[test]
fn staleness_429_trusted_until_window_reset() {
    let f = fx();
    let ahead = (TRUST_MAX_AGE_S + RATE_LIMIT_TRUST_MAX_AGE_S) / 2.0;
    let u = usage_resetting(f.now(), Some(ahead), Some(ahead));
    f.record(vec![("1", FetchRecord::success(Some(u.clone())))]);
    f.record(vec![("1", fail("http-429"))]);
    f.advance(TRUST_MAX_AGE_S + 1.0);
    f.record(vec![("1", fail("http-429"))]);
    let e = f.entry("1");
    assert!(e.trust_extended);
    assert_eq!(decided(&e), Some(u));
}

#[test]
fn staleness_429_expires_at_window_reset() {
    let f = fx();
    let u = usage_resetting(f.now(), Some(600.0), Some(600.0));
    f.record(vec![("1", FetchRecord::success(Some(u.clone())))]);
    f.record(vec![("1", fail("http-429"))]);
    f.advance(601.0);
    f.record(vec![("1", fail("http-429"))]);
    let e = f.entry("1");
    assert_eq!(decided(&e), None);
    assert_eq!(e.last_good, Some(u));
}

#[test]
fn staleness_429_without_reset_info_falls_back_to_ceiling() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.record(vec![("1", fail("http-429"))]);
    f.advance(TRUST_MAX_AGE_S + 1.0);
    f.record(vec![("1", fail("http-429"))]);
    assert_eq!(decided(&f.entry("1")), Some(usage()));
    f.advance(RATE_LIMIT_TRUST_MAX_AGE_S);
    f.record(vec![("1", fail("http-429"))]);
    assert_eq!(decided(&f.entry("1")), None);
}

// --- rate-limit trust bounds -------------------------------------------------

#[test]
fn far_future_reset_is_clamped_to_the_ceiling() {
    let f = fx();
    let far = 10.0 * 365.0 * 24.0 * 3600.0;
    let u = usage_resetting(f.now(), Some(far), Some(far));
    f.record(vec![("1", FetchRecord::success(Some(u)))]);
    f.record(vec![("1", fail("http-429"))]);
    f.advance(RATE_LIMIT_TRUST_MAX_AGE_S + 1.0);
    f.record(vec![("1", fail("http-429"))]);
    assert_eq!(decided(&f.entry("1")), None);
}

#[test]
fn trust_keys_on_earliest_future_reset() {
    let f = fx();
    let u = usage_resetting(f.now(), Some(600.0), Some(100.0 * 3600.0));
    f.record(vec![("1", FetchRecord::success(Some(u)))]);
    f.record(vec![("1", fail("http-429"))]);
    f.advance(601.0);
    f.record(vec![("1", fail("http-429"))]);
    assert_eq!(decided(&f.entry("1")), None);
}

#[test]
fn partial_metadata_still_bounded_by_ceiling() {
    let f = fx();
    let u = usage_resetting(f.now(), None, Some(100.0 * 3600.0));
    f.record(vec![("1", FetchRecord::success(Some(u)))]);
    f.record(vec![("1", fail("http-429"))]);
    f.advance(RATE_LIMIT_TRUST_MAX_AGE_S + 1.0);
    f.record(vec![("1", fail("http-429"))]);
    assert_eq!(decided(&f.entry("1")), None);
}

#[test]
fn ceiling_wins_when_reset_is_beyond_it() {
    let f = fx();
    let far = RATE_LIMIT_TRUST_MAX_AGE_S * 3.0;
    let u = usage_resetting(f.now(), Some(far), Some(far));
    f.record(vec![("1", FetchRecord::success(Some(u.clone())))]);
    f.record(vec![("1", fail("http-429"))]);
    f.advance(RATE_LIMIT_TRUST_MAX_AGE_S - 60.0);
    f.record(vec![("1", fail("http-429"))]);
    assert_eq!(decided(&f.entry("1")), Some(u));
    f.advance(120.0);
    f.record(vec![("1", fail("http-429"))]);
    assert_eq!(decided(&f.entry("1")), None);
}

// --- backoff -----------------------------------------------------------------

#[test]
fn exponential_backoff() {
    let f = fx();
    for (i, want) in [30.0, 60.0, 120.0, 240.0, 480.0, 600.0, 600.0]
        .into_iter()
        .enumerate()
    {
        f.record(vec![("1", fail("http-500"))]);
        let e = f.entry("1");
        assert_eq!(e.consecutive_failures, i as i64 + 1);
        assert!(approx(e.backoff_until.unwrap(), f.now() + want));
        f.advance(want + 1.0);
    }
}

#[test]
fn backoff_cap() {
    assert_eq!(failure_backoff_s(50, None, true), BACKOFF_CAP_S);
}

#[test]
fn huge_failure_count_does_not_overflow() {
    assert_eq!(failure_backoff_s(1025, None, true), BACKOFF_CAP_S);
    assert_eq!(failure_backoff_s(10_000, Some(90.0), true), BACKOFF_CAP_S);
    assert_eq!(failure_backoff_s(i64::MAX, None, true), BACKOFF_CAP_S);
}

#[test]
fn record_failure_on_saturated_counter_does_not_raise() {
    let f = fx();
    f.write_raw(
        &json!({
            "schemaVersion": 2,
            "accounts": {"1": {
                "email": "a@x.com",
                "consecutiveFailures": 1024,
                "lastError": "refresh-failed",
            }},
        })
        .to_string(),
    );
    f.record(vec![("1", fail("refresh-failed"))]);
    let e = f.entry("1");
    assert_eq!(e.consecutive_failures, 1025);
    assert!(approx(e.backoff_until.unwrap(), f.now() + BACKOFF_CAP_S));
}

#[test]
fn retry_after_is_the_floor() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-429", Some(90.0)))]);
    let e = f.entry("1");
    // The curve computes 30 s; the server's 90 s is the floor, no margin
    // below BACKOFF_CAP_S.
    assert!(approx(e.backoff_until.unwrap(), f.now() + 90.0));
    assert!(e.in_backoff(f.now() + 89.0));
    assert!(!e.in_backoff(f.now() + 91.0));
}

#[test]
fn own_curve_may_exceed_retry_after() {
    assert!(approx(failure_backoff_s(5, Some(10.0), true), 480.0));
    assert_eq!(BACKOFF_BASE_S * 2f64.powi(4), 480.0);
}

#[test]
fn edge_429_backoff_floors_at_edge_backoff() {
    let f = fx();
    for (i, want) in [300.0, 300.0, 300.0, 300.0, 480.0, 600.0, 600.0]
        .into_iter()
        .enumerate()
    {
        f.record(vec![("1", FetchRecord::failure("http-429", Some(0.0)))]);
        let e = f.entry("1");
        assert_eq!(e.consecutive_failures, i as i64 + 1);
        assert!(approx(e.backoff_until.unwrap(), f.now() + want));
        f.advance(want + 1.0);
    }
}

#[test]
fn a_non_429_retry_after_zero_does_not_take_the_saturated_edge() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-503", Some(0.0)))]);
    // The plain curve at one failure, not EDGE_BACKOFF_S.
    assert!(approx(f.entry("1").backoff_until.unwrap(), f.now() + 30.0));
}

#[test]
fn retry_after_floor_is_capped() {
    assert!(approx(
        failure_backoff_s(1, Some(50_000.0), true),
        RETRY_AFTER_FLOOR_CAP_S
    ));
}

#[test]
fn hour_scale_retry_after_honored() {
    assert!(approx(failure_backoff_s(1, Some(3600.0), true), 4500.0));
    const { assert!(RETRY_AFTER_FLOOR_CAP_S >= 4500.0) };
}

#[test]
fn hour_scale_margin_clears_the_measured_re_block_band() {
    assert!(failure_backoff_s(1, Some(3600.0), true) - 3600.0 >= 900.0);
}

#[test]
fn a_short_accurate_block_is_not_inflated() {
    assert_eq!(failure_backoff_s(1, Some(300.0), true), 300.0);
    assert_eq!(failure_backoff_s(1, Some(3600.0), true) - 3600.0, 900.0);
    // The boundary, both sides: an ask of exactly the cap is what the
    // saturated curve already waits.
    assert_eq!(
        failure_backoff_s(1, Some(BACKOFF_CAP_S), true),
        BACKOFF_CAP_S
    );
    assert_eq!(
        failure_backoff_s(1, Some(BACKOFF_CAP_S + 1.0), true),
        BACKOFF_CAP_S + 1.0 + 900.0
    );
}

#[test]
fn margin_survives_a_mid_block_observation() {
    // A machine polling into a block another one opened sees only the
    // remainder; an absolute margin does not decay with it.
    for remaining in [3600.0, 1800.0, 900.0] {
        let overshoot = failure_backoff_s(1, Some(remaining), true) - remaining;
        assert!(
            overshoot >= 900.0,
            "Retry-After {remaining}s lands {overshoot}s past"
        );
    }
}

#[test]
fn a_429_wait_is_the_deadline_plus_the_margin() {
    for ask in [3601.0, 3600.0, 4000.0] {
        let wait = failure_backoff_s(1, Some(ask), true);
        let expected = (ask + RETRY_AFTER_MARGIN_S).min(RETRY_AFTER_FLOOR_CAP_S);
        assert_eq!(wait, expected, "ask {ask}");
    }
}

#[test]
fn the_cap_sits_inside_the_trust_it_relies_on() {
    // The identity, not the inequality, is what bounds blind time over a
    // chain of blocks (see consecutive_blocks_go_blind...).
    assert_eq!(RETRY_AFTER_FLOOR_CAP_S, 3600.0 + RETRY_AFTER_MARGIN_S);
    const { assert!(RETRY_AFTER_FLOOR_CAP_S <= RATE_LIMIT_TRUST_MAX_AGE_S) };
    for ask in [3600.0, 4500.0, 50_000.0, 86_400.0, f64::INFINITY] {
        let wait = failure_backoff_s(1, Some(ask), true);
        assert!(wait <= RATE_LIMIT_TRUST_MAX_AGE_S, "ask {ask} -> {wait}");
    }
}

#[test]
fn each_arm_is_bounded_by_the_ceiling_its_own_trust_uses() {
    for ask in [3601.0, 4500.0, 7200.0, 86_400.0, f64::INFINITY] {
        let wait = failure_backoff_s(1, Some(ask), false);
        assert!(wait <= TRUST_MAX_AGE_S, "non-429 ask {ask} -> {wait}");
    }
    for ask in [4500.0, 7200.0, 50_000.0, 86_400.0, f64::INFINITY] {
        let wait = failure_backoff_s(1, Some(ask), true);
        assert!(
            wait <= RATE_LIMIT_TRUST_MAX_AGE_S,
            "429 ask {ask} -> {wait}"
        );
    }
}

#[test]
fn a_soon_resetting_window_can_end_trust_before_the_429_wait_releases() {
    // The reset at +1800 s (not +3600 s, where both trust branches agree)
    // makes this depend on the 429-specific trust path.
    let f = fx();
    let u = usage_resetting(f.now(), Some(1800.0), Some(100.0 * 3600.0));
    assert!(!oauth::relevant_windows(Some(&u), NO_MODELS).is_empty());

    f.record(vec![("1", FetchRecord::success(Some(u.clone())))]);
    f.record(vec![("1", FetchRecord::failure("http-429", Some(3600.0)))]);
    let wait = failure_backoff_s(1, Some(3600.0), true);
    assert!(approx(wait, 4500.0));

    f.advance(1799.0);
    let e = f.entry("1");
    assert!(e.in_backoff(f.now()));
    assert_eq!(decided(&e), Some(u));

    f.advance(2.0);
    let e = f.entry("1");
    assert!(e.in_backoff(f.now()));
    assert_eq!(decided(&e), None);

    f.advance(wait - 1801.0);
    let e = f.entry("1");
    assert!(!e.in_backoff(f.now()));
    assert_eq!(decided(&e), None);
}

#[test]
fn consecutive_blocks_go_blind_because_fetched_at_only_moves_on_success() {
    // Far-future resets only, so only the age ceiling can bind:
    //   block 1  wait [    0,  4500]  trust ends 7200  blind      0s
    //   block 2  wait [ 4500,  9000]  trust ends 7200  blind   1800s
    //   block 3  wait [ 9000, 13500]  trust ends 7200  blind   4500s
    let f = fx();
    let far = 1e9;
    let last_good = json!({
        "five_hour": {"pct": 25.0, "resets_at": iso(far)},
        "seven_day": {"pct": 10.0, "resets_at": iso(far)},
    });
    assert!(!oauth::relevant_windows(Some(&last_good), NO_MODELS).is_empty());
    assert!(earliest_reset(Some(&last_good), NO_MODELS).is_some());

    f.record(vec![("1", FetchRecord::success(Some(last_good)))]);
    let fetched_at = f.entry("1").fetched_at;

    let mut blind_per_block = Vec::new();
    let mut wait = 0.0;
    for _ in 0..3 {
        f.record(vec![("1", FetchRecord::failure("http-429", Some(3600.0)))]);
        let e = f.entry("1");
        assert_eq!(e.fetched_at, fetched_at, "a failed record moved fetchedAt");
        let block_end = e.backoff_until.unwrap();
        wait = block_end - f.now();
        let mut blind = 0.0;
        while f.now() < block_end {
            if decided(&f.entry("1")).is_none() {
                blind = block_end - f.now();
                break;
            }
            f.advance(60.0);
        }
        blind_per_block.push(blind);
        f.advance((block_end - f.now()).max(0.0));
    }
    assert!(approx(wait, 4500.0));
    assert_eq!(blind_per_block[0], 0.0);
    assert!(blind_per_block[1] > 0.0);
    assert!(approx(blind_per_block[2], wait), "{blind_per_block:?}");
}

#[test]
fn the_margin_never_lifts_the_floor_cap() {
    assert!(failure_backoff_s(1, Some(86_400.0), true) <= RETRY_AFTER_FLOOR_CAP_S);
}

#[test]
fn short_asks_stay_on_our_own_curve() {
    assert_eq!(failure_backoff_s(1, Some(90.0), true), 90.0);
    assert_eq!(failure_backoff_s(10_000, Some(90.0), true), BACKOFF_CAP_S);
}

#[test]
fn measured_burst_block_honored_exactly() {
    assert!(approx(failure_backoff_s(1, Some(300.0), true), 300.0));
}

/// Seconds a row stays un-pollable and unknown at once after failing
/// `age_at_fail` seconds after its last success with Retry-After `ask`.
fn blind_window(age_at_fail: f64, ask: f64, error: &str) -> f64 {
    let f = fx();
    let ident = one("1", "a@example.com", "");
    f.record_for(
        vec![(
            "1",
            FetchRecord::success(Some(json!({"five_hour": {"pct": 1.0}}))),
        )],
        &ident,
        None,
    );
    f.advance(age_at_fail);
    f.record_for(
        vec![("1", FetchRecord::failure(error, Some(ask)))],
        &ident,
        None,
    );
    let park_end = f.entry_for("1", &ident).backoff_until.unwrap();
    let mut t = f.now();
    let mut blind_start = None;
    while t < park_end {
        f.set_now(t);
        let e = f.entry_for("1", &ident);
        if e.in_backoff(f.now()) && decided(&e).is_none() {
            blind_start = Some(t);
            break;
        }
        t += 1.0;
    }
    blind_start.map_or(0.0, |s| park_end - s)
}

#[test]
fn park_bound_blind_window_equals_age_at_failure() {
    // The park bound caps the park, never the blind window: the ask runs from
    // the failure, trust from the last success. Non-429 arm (cap equals its
    // trust ceiling, so blind == age at failure); age 0 is the control.
    for (age, ask, expected) in [
        (0.0, 5000.0, 0.0),
        (1.0, 5000.0, 1.0),
        (120.0, 5000.0, 120.0),
        (300.0, 5000.0, 300.0),
        (1800.0, 5000.0, 1800.0),
        (3599.0, 5000.0, 3599.0),
        (300.0, 4000.0, 300.0),
        (300.0, 3600.0, 300.0),
        (300.0, 600.0, 0.0),
    ] {
        let blind = blind_window(age, ask, "http-500");
        assert!(
            (blind - expected).abs() <= 2.0,
            "age {age} ask {ask}: {blind}"
        );
    }
    // 429 arm: blind = age_at_fail - 2700, clamped to [0, park].
    for (age, ask, expected) in [
        (0.0, 5000.0, 0.0),
        (2701.0, 5000.0, 1.0),
        (3600.0, 5000.0, 900.0),
        (5000.0, 5000.0, 2300.0),
    ] {
        let blind = blind_window(age, ask, "http-429");
        assert!(
            (blind - expected).abs() <= 2.0,
            "[429] age {age} ask {ask}: {blind}"
        );
    }
}

// --- identity guard ----------------------------------------------------------

#[test]
fn slot_reuse_hides_old_usage() {
    let f = fx();
    f.record(vec![("1", ok())]);
    assert_eq!(
        f.entry_for("1", &one("1", "new@x.com", "")),
        UsageEntry::default()
    );
}

#[test]
fn same_email_different_org_is_a_different_account() {
    let f = fx();
    f.record(vec![("1", ok())]);
    assert_eq!(
        f.entry_for("1", &one("1", "a@x.com", "org-9")),
        UsageEntry::default()
    );
}

#[test]
fn write_replaces_mismatched_row() {
    let f = fx();
    f.record(vec![("1", ok())]);
    let rebound = one("1", "new@x.com", "");
    f.record_for(vec![("1", fail("timeout"))], &rebound, None);
    let e = f.entry_for("1", &rebound);
    assert_eq!(e.last_good, None);
    assert_eq!(e.consecutive_failures, 1);
}

#[test]
fn untouched_slots_survive_subset_writes() {
    let f = fx();
    f.record(vec![("1", ok()), ("2", ok())]);
    f.record_for(vec![("1", fail("timeout"))], &one("1", "a@x.com", ""), None);
    assert_eq!(f.entry("2").last_good, Some(usage()));
}

#[test]
fn a_missing_organization_uuid_matches_an_empty_one_only() {
    let f = fx();
    f.write_raw(
        &json!({"schemaVersion": 2, "accounts": {
            "1": {"email": "a@x.com", "fetchedAt": START, "lastGood": usage()},
            "2": {"email": "b@x.com", "fetchedAt": START, "lastGood": usage()},
        }})
        .to_string(),
    );
    assert_eq!(f.entry("1").last_good, Some(usage()));
    assert_eq!(f.entry("2").last_good, None);
}

// --- claims ------------------------------------------------------------------

#[test]
fn claim_marks_in_flight() {
    let f = fx();
    let claims = f.store.claim(&["1"], &ident()).unwrap();
    assert_eq!(keys(&claims), set(&["1"]));
    assert_eq!(claims["1"].len(), 32);
    assert!(claims["1"].bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(f.entry("1").claimed(f.now()));
    f.advance(CLAIM_TTL_S + 1.0);
    assert!(!f.entry("1").claimed(f.now()));
}

#[test]
fn legacy_last_attempt_claim_is_honored_during_schema_overlap() {
    let f = fx();
    f.store.claim(&["1"], &ident()).unwrap();
    let mut raw = f.raw();
    let row = raw["accounts"]["1"].as_object_mut().unwrap();
    row.remove("claimId");
    row.remove("claimUntil");
    f.write_raw(&raw.to_string());

    assert!(f.entry("1").claimed(f.now()));
    assert!(f.reserve(&["1"], true).is_empty());
    f.advance(11.0);
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
}

#[test]
fn claim_does_not_touch_measurement() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.advance(100.0);
    f.store.claim(&["1"], &ident()).unwrap();
    let e = f.entry("1");
    assert_eq!(e.last_good, Some(usage()));
    assert_eq!(e.age_s, Some(100.0));
}

#[test]
fn live_claim_outlasts_urgent_poll_interval() {
    let f = fx();
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
    f.advance(61.0);
    assert!(f.reserve(&["1"], false).is_empty());
}

#[test]
fn record_releases_long_claim_immediately() {
    let f = fx();
    let claims = f.reserve(&["1"], true);
    assert!(f.entry("1").claimed(f.now()));
    assert_eq!(
        f.record_for(vec![("1", ok())], &ident(), Some(&claims)),
        set(&["1"])
    );
    assert!(!f.entry("1").claimed(f.now()));
}

#[test]
fn failure_releases_claim() {
    let f = fx();
    let claims = f.reserve(&["1"], true);
    assert_eq!(
        f.record_for(vec![("1", fail("timeout"))], &ident(), Some(&claims)),
        set(&["1"])
    );
    let e = f.entry("1");
    assert!(!e.claimed(f.now()));
    assert_eq!(e.last_error.as_deref(), Some("timeout"));
}

#[test]
fn sentinel_releases_claim_without_persisting_state() {
    let f = fx();
    let claims = f.reserve(&["1"], true);
    let claimed_at = f.entry("1").last_attempt_at;
    f.advance(1.0);
    assert_eq!(
        f.record_for(
            vec![("1", FetchRecord::sentinel("token expired"))],
            &ident(),
            Some(&claims)
        ),
        set(&["1"])
    );
    let e = f.entry("1");
    assert!(!e.claimed(f.now()));
    assert_eq!(e.last_attempt_at, claimed_at);
    assert_eq!(e.sentinel, None);
    assert_eq!(e.last_good, None);
}

#[test]
fn expired_writer_cannot_clear_or_overwrite_new_lease() {
    let f = fx();
    let first = f.reserve(&["1"], true);
    f.advance(CLAIM_TTL_S + 1.0);
    let second = f.reserve(&["1"], true);
    assert_ne!(first["1"], second["1"]);

    assert!(
        f.record_for(vec![("1", fail("timeout"))], &ident(), Some(&first))
            .is_empty()
    );
    let e = f.entry("1");
    assert!(e.claimed(f.now()));
    assert_eq!(e.last_error, None);

    assert_eq!(
        f.record_for(vec![("1", ok())], &ident(), Some(&second)),
        set(&["1"])
    );
    assert_eq!(f.entry("1").last_good, Some(usage()));
}

#[test]
fn stale_writer_cannot_replace_a_rebound_identity() {
    let f = fx();
    let stale_claim = f.reserve(&["1"], true);
    let rebound = one("1", "new@x.com", "org-new");
    let won = f
        .store
        .reserve(&["1"], &rebound, true, false, NONE)
        .unwrap();
    assert_eq!(keys(&won), set(&["1"]));

    assert!(
        f.record_for(vec![("1", ok())], &ident(), Some(&stale_claim))
            .is_empty()
    );
    let e = f.entry_for("1", &rebound);
    assert!(e.claimed(f.now()));
    assert_eq!(e.last_good, None);
}

#[test]
fn partial_records_can_reuse_their_explicit_claims() {
    let f = fx();
    let claims = f.reserve(&["1", "2"], true);
    assert_eq!(
        f.record_for(vec![("1", ok())], &ident(), Some(&claims)),
        set(&["1"])
    );
    assert!(f.entry("2").claimed(f.now()));
    assert_eq!(
        f.record_for(vec![("2", ok())], &ident(), Some(&claims)),
        set(&["2"])
    );
    let entries = f.entries();
    assert_eq!(entries["1"].last_good, Some(usage()));
    assert_eq!(entries["2"].last_good, Some(usage()));
}

#[test]
fn mixed_record_accepts_only_the_current_claim() {
    let f = fx();
    let first = f.reserve(&["1", "2"], true);
    f.advance(CLAIM_TTL_S + 1.0);
    let second = f.reserve(&["1"], true);
    assert_ne!(first["1"], second["1"]);

    let accepted = f.record_for(
        vec![("1", fail("timeout")), ("2", ok())],
        &ident(),
        Some(&first),
    );
    assert_eq!(accepted, set(&["2"]));
    let entries = f.entries();
    assert_eq!(entries["1"].last_error, None);
    assert!(entries["1"].claimed(f.now()));
    assert_eq!(entries["2"].last_good, Some(usage()));
}

#[test]
fn unfenced_record_cannot_overwrite_a_live_claim() {
    let f = fx();
    let claims = f.reserve(&["1"], true);
    assert!(f.record(vec![("1", fail("timeout"))]).is_empty());
    let e = f.entry("1");
    assert!(e.claimed(f.now()));
    assert_eq!(e.last_error, None);
    assert_eq!(
        f.record_for(vec![("1", ok())], &ident(), Some(&claims)),
        set(&["1"])
    );
}

#[test]
fn unfenced_record_accepts_after_a_claim_expires() {
    let f = fx();
    f.reserve(&["1"], true);
    f.advance(CLAIM_TTL_S + 1.0);
    assert_eq!(f.record(vec![("1", ok())]), set(&["1"]));
    let e = f.entry("1");
    assert_eq!(e.last_good, Some(usage()));
    assert!(!e.claimed(f.now()));
}

#[test]
fn credential_refresh_revokes_an_old_fetch_claim() {
    let f = fx();
    let claims = f.reserve(&["1"], true);
    f.clear(&["1"], None);
    assert!(
        f.record_for(vec![("1", fail("invalid_grant"))], &ident(), Some(&claims))
            .is_empty()
    );
    let e = f.entry("1");
    assert!(!e.claimed(f.now()));
    assert!(!e.token_dead(None));
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
}

#[test]
fn success_commits_its_new_plan_without_a_duplicate_window() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.plan("1", Some(f.now() + 60.0), Some(60.0));
    f.advance(61.0);
    let claims = f.reserve(&["1"], false);
    assert_eq!(keys(&claims), set(&["1"]));

    let next_poll = f.now() + 300.0;
    let plans = [("1".to_owned(), (Some(next_poll), Some(300.0)))]
        .into_iter()
        .collect();
    f.store
        .record(
            &outcomes(vec![("1", ok())]),
            &ident(),
            Some(&claims),
            Some(&plans),
        )
        .unwrap();
    let e = f.entry("1");
    assert_eq!(e.next_poll_at, Some(next_poll));
    assert_eq!(e.poll_interval_s, Some(300.0));
    assert!(f.reserve(&["1"], false).is_empty());
}

// --- sentinels ---------------------------------------------------------------

#[test]
fn sentinel_record_is_a_store_noop() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.record(vec![("1", FetchRecord::sentinel("token expired"))]);
    let e = f.entry("1");
    assert_eq!(e.sentinel, None);
    assert_eq!(e.last_good, Some(usage()));
}

#[test]
fn refused_credential_stamp_rides_a_sentinel() {
    let f = fx();
    let stamped = FetchRecord {
        rejected_fp: Some("sha256-at:abc".into()),
        ..FetchRecord::sentinel("token expired")
    };
    f.record(vec![("1", stamped)]);
    assert_eq!(
        f.entry("1").rejected_fingerprint.as_deref(),
        Some("sha256-at:abc")
    );
    f.record(vec![("1", FetchRecord::sentinel("token expired"))]);
    assert_eq!(
        f.entry("1").rejected_fingerprint.as_deref(),
        Some("sha256-at:abc")
    );
    f.record(vec![("1", ok())]);
    assert_eq!(f.entry("1").rejected_fingerprint, None);
}

#[test]
fn overlay_wins_decisions_but_not_display() {
    let f = fx();
    f.record(vec![("1", ok())]);
    let e = with_sentinel(f.entry("1"), Some("token expired"));
    assert_eq!(decided(&e), Some(json!("token expired")));
    assert_eq!(e.last_good, Some(usage()));
}

#[test]
fn with_sentinel_none_is_identity() {
    let e = UsageEntry {
        last_good: Some(usage()),
        ..Default::default()
    };
    assert_eq!(with_sentinel(e.clone(), None), e);
}

// --- freshness and poll plans ------------------------------------------------

#[test]
fn fresh_within_serve_ttl() {
    let f = fx();
    f.record(vec![("1", ok())]);
    let e = f.entry("1");
    assert!(e.fresh(f.now()));
    assert!(e.fresh(f.now() + SERVE_TTL_S));
    assert!(!e.fresh(f.now() + SERVE_TTL_S + 1.0));
}

#[test]
fn set_and_read_poll_plan() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.plan("1", Some(f.now() + 120.0), Some(120.0));
    let e = f.entry("1");
    assert_eq!(e.next_poll_at, Some(f.now() + 120.0));
    assert_eq!(e.poll_interval_s, Some(120.0));
    assert_eq!(e.last_good, Some(usage()));
}

#[test]
fn poll_plan_clear() {
    let f = fx();
    f.plan("1", Some(f.now() + 120.0), Some(120.0));
    f.plan("1", None, None);
    let e = f.entry("1");
    assert_eq!(e.next_poll_at, None);
    assert_eq!(e.poll_interval_s, None);
}

// --- due candidate -----------------------------------------------------------

const NOW: f64 = 1_000_000.0;

fn entries_of(items: Vec<(&str, UsageEntry)>) -> BTreeMap<String, UsageEntry> {
    items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

fn fetched(ago: f64) -> UsageEntry {
    UsageEntry {
        fetched_at: Some(NOW - ago),
        age_s: Some(ago),
        ..Default::default()
    }
}

#[test]
fn missing_entry_is_most_due() {
    let e = entries_of(vec![("3", fetched(60.0))]);
    assert_eq!(due_candidate(&["2", "3"], &e, NOW).as_deref(), Some("2"));
}

#[test]
fn never_fetched_beats_fetched() {
    let e = entries_of(vec![("2", fetched(999.0)), ("3", UsageEntry::default())]);
    assert_eq!(due_candidate(&["2", "3"], &e, NOW).as_deref(), Some("3"));
}

#[test]
fn stalest_fetched_wins() {
    let e = entries_of(vec![("2", fetched(60.0)), ("3", fetched(300.0))]);
    assert_eq!(due_candidate(&["2", "3"], &e, NOW).as_deref(), Some("3"));
}

#[test]
fn sentinel_accounts_skipped() {
    let e = entries_of(vec![(
        "2",
        UsageEntry {
            sentinel: Some("api-key".into()),
            ..Default::default()
        },
    )]);
    assert_eq!(due_candidate(&["2"], &e, NOW), None);
}

#[test]
fn backoff_skipped_until_it_expires() {
    let e = entries_of(vec![(
        "2",
        UsageEntry {
            backoff_until: Some(NOW + 10.0),
            ..Default::default()
        },
    )]);
    assert_eq!(due_candidate(&["2"], &e, NOW), None);
    assert_eq!(due_candidate(&["2"], &e, NOW + 11.0).as_deref(), Some("2"));
}

#[test]
fn future_next_poll_at_skipped() {
    let e = entries_of(vec![
        (
            "2",
            UsageEntry {
                fetched_at: Some(NOW - 300.0),
                next_poll_at: Some(NOW + 60.0),
                ..Default::default()
            },
        ),
        (
            "3",
            UsageEntry {
                fetched_at: Some(NOW - 60.0),
                ..Default::default()
            },
        ),
    ]);
    assert_eq!(due_candidate(&["2", "3"], &e, NOW).as_deref(), Some("3"));
}

fn parked(last_good: Value, next_in: f64, interval: f64) -> UsageEntry {
    UsageEntry {
        last_good: Some(last_good),
        fetched_at: Some(NOW - 400.0),
        age_s: Some(400.0),
        next_poll_at: Some(NOW + next_in),
        poll_interval_s: Some(interval),
        ..Default::default()
    }
}

#[test]
fn reset_parked_exhausted_plan_is_due_for_repair() {
    let e = entries_of(vec![(
        "2",
        parked(json!({"seven_day": {"pct": 100.0}}), 86_400.0, 300.0),
    )]);
    assert_eq!(due_candidate(&["2"], &e, NOW).as_deref(), Some("2"));
}

#[test]
fn bounded_exhausted_plan_is_not_due_early() {
    let e = entries_of(vec![(
        "2",
        parked(json!({"seven_day": {"pct": 100.0}}), 600.0, 600.0),
    )]);
    assert_eq!(due_candidate(&["2"], &e, NOW), None);
}

#[test]
fn parked_plan_is_repaired_after_scoped_model_is_deselected() {
    let lg = json!({
        "five_hour": {"pct": 10.0},
        "seven_day": {"pct": 10.0},
        "scoped": [{"name": "Fable", "pct": 100.0}],
    });
    let e = entries_of(vec![("2", parked(lg, 86_400.0, 300.0))]);
    assert_eq!(due_candidate(&["2"], &e, NOW).as_deref(), Some("2"));
}

#[test]
fn attempted_but_unmeasured_slot_yields_to_an_older_due_row() {
    let touched = |f: Option<f64>, a: f64| UsageEntry {
        fetched_at: f,
        last_attempt_at: Some(a),
        ..Default::default()
    };
    let mut e = entries_of(vec![
        ("2", touched(Some(NOW - 400.0), NOW - 400.0)),
        ("3", touched(None, NOW - 60.0)),
    ]);
    assert_eq!(due_candidate(&["2", "3"], &e, NOW).as_deref(), Some("2"));
    e.insert("2".into(), touched(Some(NOW - 30.0), NOW - 30.0));
    assert_eq!(due_candidate(&["2", "3"], &e, NOW).as_deref(), Some("3"));
}

#[test]
fn adopted_reading_counts_as_a_touch() {
    let touched = |f: f64, a: f64| UsageEntry {
        fetched_at: Some(f),
        last_attempt_at: Some(a),
        ..Default::default()
    };
    let e = entries_of(vec![
        ("2", touched(NOW - 30.0, NOW - 900.0)),
        ("3", touched(NOW - 600.0, NOW - 600.0)),
    ]);
    assert_eq!(due_candidate(&["2", "3"], &e, NOW).as_deref(), Some("3"));
}

#[test]
fn none_when_no_candidates() {
    assert_eq!(due_candidate(NONE, &BTreeMap::new(), NOW), None);
}

// --- dead-token quarantine ---------------------------------------------------

#[test]
fn invalid_grant_advances_strikes() {
    let f = fx();
    f.record(vec![("1", fail("invalid_grant"))]);
    assert_eq!(f.entry("1").auth_dead_strikes, 1);
    f.record(vec![("1", fail("invalid_grant"))]);
    assert_eq!(f.entry("1").auth_dead_strikes, 2);
}

#[test]
fn transient_error_does_not_advance_or_reset() {
    let f = fx();
    f.record(vec![("1", fail("invalid_grant"))]);
    f.record(vec![("1", fail("http-429"))]);
    assert_eq!(f.entry("1").auth_dead_strikes, 1);
}

#[test]
fn success_resets_strikes() {
    let f = fx();
    f.record(vec![("1", fail("invalid_grant"))]);
    f.record(vec![("1", fail("invalid_grant"))]);
    f.record(vec![("1", ok())]);
    assert_eq!(f.entry("1").auth_dead_strikes, 0);
}

#[test]
fn token_dead_at_threshold() {
    let f = fx();
    assert!(!f.entry("1").token_dead(None));
    f.record(vec![("1", fail("invalid_grant"))]);
    assert!(f.entry("1").token_dead(None));
    assert!(!f.entry("1").token_dead_at(2, None));
}

#[test]
fn no_refresh_token_strikes_too() {
    let f = fx();
    f.record(vec![("1", fail("no_refresh_token"))]);
    assert!(f.entry("1").token_dead(None));
}

#[test]
fn transient_error_alone_never_marks_dead() {
    let f = fx();
    for _ in 0..5 {
        f.record(vec![("1", fail("http-429"))]);
    }
    assert!(!f.entry("1").token_dead(None));
}

#[test]
fn due_candidate_skips_dead_token() {
    let f = fx();
    f.record(vec![("1", fail("invalid_grant"))]);
    f.record(vec![("1", fail("invalid_grant"))]);
    f.advance(10_000.0);
    let entries = f.entries();
    assert!(entries["1"].token_dead(None));
    assert_eq!(due_candidate(&["1"], &entries, f.now()), None);
}

#[test]
fn clear_dead_token_lifts_quarantine() {
    let f = fx();
    f.record(vec![("1", fail("invalid_grant"))]);
    f.record(vec![("1", fail("invalid_grant"))]);
    assert!(f.entry("1").token_dead(None));
    f.clear(&["1"], None);
    let e = f.entry("1");
    assert_eq!(e.auth_dead_strikes, 0);
    assert!(!e.token_dead(None));
    assert_eq!(e.last_error, None);
    assert_eq!(e.backoff_until, None);
}

fn outcome_429() -> Vec<(&'static str, FetchRecord)> {
    vec![("1", FetchRecord::failure("http-429", Some(900.0)))]
}

fn struck_and_leased(f: &Fx) -> Claims {
    f.record(vec![("1", fail("invalid_grant"))]);
    f.advance(TRUST_MAX_AGE_S);
    f.reserve_with(&["1"], false, false, &["1"])
}

fn claims_of(items: &[(&str, &str)]) -> Claims {
    items
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn a_lease_holders_clear_keeps_its_lease() {
    let f = fx();
    let claims = struck_and_leased(&f);
    assert_eq!(f.clear(&["1"], Some(&claims)), set(&["1"]));
    assert!(!f.entry("1").token_dead(None));
    assert_eq!(
        f.record_for(outcome_429(), &ident(), Some(&claims)),
        set(&["1"])
    );
    let e = f.entry("1");
    assert_eq!(e.last_error.as_deref(), Some("http-429"));
    assert_eq!(e.consecutive_failures, 1);
    assert!(e.backoff_until.unwrap() >= f.now() + 900.0);
}

#[test]
fn a_collector_without_the_lease_leaves_a_leased_row_alone() {
    let f = fx();
    let claims = struck_and_leased(&f);
    assert!(f.clear(&["1"], Some(&Claims::new())).is_empty());
    assert!(
        f.clear(&["1"], Some(&claims_of(&[("1", "not-mine")])))
            .is_empty()
    );
    assert!(f.entry("1").token_dead(None));
    assert_eq!(
        f.record_for(outcome_429(), &ident(), Some(&claims)),
        set(&["1"])
    );
    assert_eq!(f.clear(&["1"], Some(&Claims::new())), set(&["1"]));
    assert!(!f.entry("1").token_dead(None));
}

#[test]
fn a_collector_arriving_after_the_strike_is_gone_clears_nothing() {
    let f = fx();
    let claims = struck_and_leased(&f);
    f.clear(&["1"], Some(&claims));
    f.record_for(outcome_429(), &ident(), Some(&claims));
    let deadline = f.entry("1").backoff_until;
    assert!(f.clear(&["1"], Some(&Claims::new())).is_empty());
    let e = f.entry("1");
    assert_eq!(e.last_error.as_deref(), Some("http-429"));
    assert_eq!(e.backoff_until, deadline);
}

#[test]
fn a_lease_nobody_finished_stops_holding_the_row_when_it_expires() {
    let f = fx();
    struck_and_leased(&f);
    f.advance(CLAIM_TTL_S + 1.0);
    assert_eq!(f.clear(&["1"], Some(&Claims::new())), set(&["1"]));
}

#[test]
fn a_clear_without_claims_takes_the_lease_with_it() {
    let f = fx();
    let claims = struck_and_leased(&f);
    assert_eq!(f.clear(&["1"], None), set(&["1"]));
    assert!(
        f.record_for(outcome_429(), &ident(), Some(&claims))
            .is_empty()
    );
}

// --- reserve -----------------------------------------------------------------

fn make_stale(f: &Fx) {
    f.record(vec![("1", ok())]);
    f.advance(SERVE_TTL_S + CLAIM_TTL_S + 1.0);
}

#[test]
fn reserve_wins_and_stamps() {
    let f = fx();
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
    assert!(f.reserve(&["1"], true).is_empty());
    assert!(f.reserve(&["1"], false).is_empty());
}

#[test]
fn fresh_entry_not_won() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.advance(CLAIM_TTL_S + 1.0);
    assert!(f.reserve(&["1"], true).is_empty());
}

#[test]
fn respect_plans_waits_for_next_poll() {
    let f = fx();
    make_stale(&f);
    f.plan("1", Some(f.now() + 300.0), Some(300.0));
    assert!(f.reserve(&["1"], true).is_empty());
    f.advance(301.0);
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
}

#[test]
fn overslept_repair_rechecks_current_plan_under_lock() {
    let f = fx();
    make_stale(&f);
    f.plan("1", Some(f.now() + 86_400.0), Some(300.0));
    let claims = f.reserve_with(&["1"], true, true, NONE);
    assert_eq!(keys(&claims), set(&["1"]));

    let plans = [("1".to_owned(), (Some(f.now() + 300.0), Some(300.0)))]
        .into_iter()
        .collect();
    let accepted = f
        .store
        .record(
            &outcomes(vec![("1", ok())]),
            &ident(),
            Some(&claims),
            Some(&plans),
        )
        .unwrap();
    assert_eq!(accepted, set(&["1"]));
    f.advance(SERVE_TTL_S + 1.0);
    f.plan("1", Some(f.now() + 300.0), Some(300.0));
    assert!(f.reserve_with(&["1"], false, true, NONE).is_empty());
}

#[test]
fn scheduler_beats_the_ttl_when_due() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.plan("1", Some(f.now() + 60.0), Some(60.0));
    f.advance(61.0);
    assert!(f.reserve(&["1"], true).is_empty());
    assert_eq!(keys(&f.reserve(&["1"], false)), set(&["1"]));
}

#[test]
fn scheduler_may_fetch_a_not_due_stale_entry() {
    let f = fx();
    make_stale(&f);
    f.plan("1", Some(f.now() + 600.0), Some(600.0));
    assert_eq!(keys(&f.reserve(&["1"], false)), set(&["1"]));
}

#[test]
fn backoff_blocks_both_modes() {
    let f = fx();
    f.record(vec![("1", fail("timeout"))]);
    f.advance(BACKOFF_BASE_S - 1.0);
    assert!(f.reserve(&["1"], true).is_empty());
    assert!(f.reserve(&["1"], false).is_empty());
}

#[test]
fn dead_token_never_won() {
    let f = fx();
    f.record(vec![("1", fail("invalid_grant"))]);
    f.advance(TRUST_MAX_AGE_S);
    assert!(f.reserve(&["1"], true).is_empty());
    assert!(f.reserve(&["1"], false).is_empty());
}

#[test]
fn struck_ok_lifts_the_dead_token_gate_for_the_named_slot_only() {
    let f = fx();
    f.record(vec![
        ("1", fail("invalid_grant")),
        ("2", fail("invalid_grant")),
    ]);
    f.advance(TRUST_MAX_AGE_S);
    let won = f.reserve_with(&["1", "2"], true, false, &["1"]);
    assert_eq!(keys(&won), set(&["1"]));
    // Winning the claim clears nothing: the outcome decides the strike.
    assert!(f.entry("1").token_dead(None));
}

#[test]
fn struck_ok_still_waits_out_backoff_and_a_live_claim() {
    let f = fx();
    f.record(vec![("1", fail("invalid_grant"))]);
    f.advance(BACKOFF_BASE_S - 1.0);
    assert!(f.reserve_with(&["1"], false, false, &["1"]).is_empty());
    f.advance(2.0);
    assert_eq!(
        keys(&f.reserve_with(&["1"], false, false, &["1"])),
        set(&["1"])
    );
    assert!(f.reserve_with(&["1"], false, false, &["1"]).is_empty());
}

#[test]
fn unknown_row_and_identity_mismatch_win() {
    let f = fx();
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
    f.record(vec![("2", ok())]);
    let other = one("2", "new@x.com", "org-9");
    let won = f.store.reserve(&["2"], &other, true, false, NONE).unwrap();
    assert_eq!(keys(&won), set(&["2"]));
}

// --- last 429 marker ---------------------------------------------------------

#[test]
fn last_429_survives_recovery() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-429", Some(0.0)))]);
    let t429 = f.now();
    f.advance(400.0);
    f.record(vec![("1", ok())]);
    let e = f.entry("1");
    assert_eq!(e.consecutive_failures, 0);
    assert!(approx(e.last_429_at.unwrap(), t429));
}

#[test]
fn non_429_failures_leave_the_marker_alone() {
    let f = fx();
    f.record(vec![("1", fail("timeout"))]);
    assert_eq!(f.entry("1").last_429_at, None);
}

// --- recency across an honoured block ----------------------------------------

#[test]
fn recent_429_true_at_first_success_after_hour_block() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-429", Some(3600.0)))]);
    let before = f.entry("1");
    f.advance(before.backoff_until.unwrap() - f.now());
    assert!(before.recent_429(f.now()));
}

#[test]
fn recent_429_false_once_window_truly_elapsed() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-429", Some(3600.0)))]);
    let before = f.entry("1");
    f.advance(before.backoff_until.unwrap() - f.now() + RECENT_429_WINDOW_S + 1.0);
    assert!(!before.recent_429(f.now()));
}

#[test]
fn short_retry_after_recency_still_expires_normally() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-429", Some(0.0)))]);
    let before = f.entry("1");
    f.advance(before.backoff_until.unwrap() - f.now());
    assert!(before.recent_429(f.now()));
    f.advance(RECENT_429_WINDOW_S);
    assert!(!before.recent_429(f.now()));
}

#[test]
fn unrelated_timeout_does_not_re_arm_recency() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-429", Some(0.0)))]);
    f.advance(400.0);
    f.record(vec![("1", ok())]);
    f.advance(RECENT_429_WINDOW_S + 5000.0);
    assert!(!f.entry("1").recent_429(f.now()));
    f.record(vec![("1", fail("timeout"))]);
    let before = f.entry("1");
    assert_eq!(before.last_error.as_deref(), Some("timeout"));
    assert!(before.last_429_at.is_some());
    f.advance(before.backoff_until.unwrap() - f.now());
    assert!(!before.recent_429(f.now()));
}

// --- the post-429 floor engages through the store ----------------------------

fn plan_after(before: &UsageEntry, after: &UsageEntry, recent: bool, now: f64) -> (f64, f64) {
    poll_policy::plan_after_fetch(
        &PlanInput {
            prev_interval_s: before.poll_interval_s,
            prev_usage: before.last_good.as_ref(),
            new_usage: after.last_good.as_ref(),
            is_active: false,
            threshold: 90.0,
            models: NO_MODELS,
            recent_429: recent,
            now,
            weekly_threshold: None,
        },
        &mut || 0.5,
    )
}

fn plan_after_first_success(f: &Fx, legacy_recency: bool) -> (bool, f64) {
    f.record(vec![("1", FetchRecord::failure("http-429", Some(3600.0)))]);
    let before = f.entry("1");
    f.advance(before.backoff_until.unwrap() - f.now());
    f.record(vec![("1", ok())]);
    let after = f.entry("1");
    let recent = if legacy_recency {
        before
            .last_429_at
            .is_some_and(|t| f.now() - t < RECENT_429_WINDOW_S)
    } else {
        before.recent_429(f.now())
    };
    (recent, plan_after(&before, &after, recent, f.now()).1)
}

#[test]
fn floor_engages_at_first_post_block_success() {
    let f = fx();
    let (recent, interval) = plan_after_first_success(&f, false);
    assert!(recent);
    assert!(interval >= poll_policy::POST_429_MIN_INTERVAL_S);
}

#[test]
fn legacy_recency_would_drop_the_floor() {
    let f = fx();
    let (recent, interval) = plan_after_first_success(&f, true);
    assert!(!recent);
    assert!(interval < poll_policy::POST_429_MIN_INTERVAL_S);
}

#[test]
fn repeated_429_episodes_converge_to_the_wide_ceiling() {
    let f = fx();
    let mut intervals = Vec::new();
    for _ in 0..6 {
        f.record(vec![("1", FetchRecord::failure("http-429", Some(60.0)))]);
        let before = f.entry("1");
        f.advance(before.backoff_until.unwrap() - f.now());
        f.record(vec![("1", ok())]);
        let after = f.entry("1");
        let (next, interval) = plan_after(&before, &after, before.recent_429(f.now()), f.now());
        f.plan("1", Some(next), Some(interval));
        intervals.push(interval);
        f.advance(10.0);
    }
    let mut sorted = intervals.clone();
    sorted.sort_by(f64::total_cmp);
    assert_eq!(intervals, sorted);
    assert_eq!(*intervals.last().unwrap(), POST_429_MAX_INTERVAL_S);
    assert!(intervals[0] < intervals[2] && intervals[2] < POST_429_MAX_INTERVAL_S);
}

// --- claim trust bridge ------------------------------------------------------

#[test]
fn in_flight_claim_keeps_decision_trust() {
    let f = fx();
    f.record(vec![("1", ok())]);
    f.plan("1", Some(f.now() + 400.0), Some(400.0));
    f.advance(401.0);
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
    let e = f.entry("1");
    assert!(e.trust_extended);
    assert_eq!(decided(&e), Some(usage()));
    f.advance(CLAIM_TTL_S);
    assert_eq!(decided(&f.entry("1")), None);
}

// --- fingerprint-bound strikes -----------------------------------------------

fn record_invalid_grant(f: &Fx, fp: Option<&str>) -> Identities {
    let identities = one("1", "a@example.com", "");
    let claims = f
        .store
        .reserve(&["1"], &identities, false, false, NONE)
        .unwrap();
    let rec = FetchRecord {
        struck_fp: fp.map(str::to_owned),
        ..fail("invalid_grant")
    };
    f.record_for(vec![("1", rec)], &identities, Some(&claims));
    identities
}

#[test]
fn strike_stamps_fingerprint() {
    let f = fx();
    let ids = record_invalid_grant(&f, Some("fp-A"));
    let e = f.entry_for("1", &ids);
    assert_eq!(e.auth_dead_strikes, 1);
    assert!(e.token_dead(Some("fp-A")));
}

#[test]
fn strike_unbinds_on_fingerprint_mismatch() {
    let f = fx();
    let ids = record_invalid_grant(&f, Some("fp-A"));
    assert!(!f.entry_for("1", &ids).token_dead(Some("fp-B")));
}

#[test]
fn strike_without_fp_binds_unconditionally() {
    let f = fx();
    let ids = record_invalid_grant(&f, None);
    assert!(f.entry_for("1", &ids).token_dead(Some("fp-anything")));
}

#[test]
fn legacy_strike_overwrites_stale_fingerprint() {
    let f = fx();
    let ids = one("1", "a@b.c", "");
    let struck = |fp: Option<&str>| FetchRecord {
        struck_fp: fp.map(str::to_owned),
        ..fail("invalid_grant")
    };
    f.record_for(vec![("1", struck(Some("sha256:old")))], &ids, None);
    f.store.clear_dead_token(&["1"], &ids, None).unwrap();
    f.record_for(vec![("1", struck(None))], &ids, None);
    let e = f.entry_for("1", &ids);
    assert_eq!(e.struck_fingerprint, None);
    assert!(e.token_dead(Some("sha256:new")));
}

#[test]
fn a_legacy_restrike_overwrites_a_live_stale_fingerprint() {
    // Nothing nulls the field between the strikes here, so a conditional
    // write would leave the old fingerprint bound to the new strike.
    let f = fx();
    let ids = one("1", "a@b.c", "");
    let struck = |fp: Option<&str>| FetchRecord {
        struck_fp: fp.map(str::to_owned),
        ..fail("invalid_grant")
    };
    f.record_for(vec![("1", struck(Some("sha256:old")))], &ids, None);
    assert_eq!(
        f.entry_for("1", &ids).struck_fingerprint.as_deref(),
        Some("sha256:old")
    );
    f.record_for(vec![("1", struck(None))], &ids, None);
    let e = f.entry_for("1", &ids);
    assert_eq!(e.struck_fingerprint, None);
    assert!(e.token_dead(Some("sha256:new")));
}

#[test]
fn clear_dead_token_drops_fingerprint() {
    let f = fx();
    let ids = one("1", "a@b.c", "");
    let rec = FetchRecord {
        struck_fp: Some("sha256:old".into()),
        ..fail("invalid_grant")
    };
    f.record_for(vec![("1", rec)], &ids, None);
    f.store.clear_dead_token(&["1"], &ids, None).unwrap();
    assert_eq!(f.entry_for("1", &ids).struck_fingerprint, None);
}

// --- adopt -------------------------------------------------------------------

#[test]
fn reading_is_backdated_by_its_age() {
    let f = fx();
    assert_eq!(f.adopt(vec![("1", usage(), 40.0)], None), set(&["1"]));
    let e = f.entry("1");
    assert_eq!(e.last_good, Some(usage()));
    assert_eq!(e.fetched_at, Some(f.now() - 40.0));
    assert_eq!(e.age_s, Some(40.0));
}

#[test]
fn never_downgrades_a_newer_local_reading() {
    let f = fx();
    let local = json!({"five_hour": {"pct": 60.0}});
    f.record(vec![("1", FetchRecord::success(Some(local.clone())))]);
    f.advance(10.0);
    assert!(f.adopt(vec![("1", usage(), 30.0)], None).is_empty());
    assert_eq!(f.entry("1").last_good, Some(local));
}

#[test]
fn fetch_state_is_left_alone() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-429", Some(0.0)))]);
    let before = f.entry("1");
    f.adopt(vec![("1", usage(), 0.0)], None);
    let after = f.entry("1");
    assert_eq!(after.last_good, Some(usage()));
    assert_eq!(after.consecutive_failures, 1);
    assert_eq!(before.consecutive_failures, 1);
    assert_eq!(after.last_error.as_deref(), Some("http-429"));
    assert_eq!(after.backoff_until, before.backoff_until);
    assert_eq!(after.last_429_at, before.last_429_at);
}

#[test]
fn hold_keeps_every_mode_off_until_it_lapses() {
    let f = fx();
    f.adopt(vec![("1", usage(), 0.0)], Some(600.0));
    f.advance(SERVE_TTL_S + 1.0);
    assert!(f.reserve(&["1"], true).is_empty());
    assert!(f.reserve(&["1"], false).is_empty());
    assert!(f.reserve_with(&["1"], false, true, NONE).is_empty());
    f.advance(600.0);
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
}

#[test]
fn held_reading_stays_decision_trusted() {
    let f = fx();
    f.adopt(vec![("1", usage(), 0.0)], Some(900.0));
    f.advance(STALE_OK_S + 1.0);
    let e = f.entry("1");
    assert!(e.held(f.now()));
    assert_eq!(decided(&e), Some(usage()));
    f.advance(900.0);
    assert_eq!(decided(&f.entry("1")), None);
}

#[test]
fn hold_never_outlives_the_trust_ceiling() {
    let f = fx();
    f.adopt(vec![("1", usage(), 3000.0)], Some(3600.0));
    let e = f.entry("1");
    assert!(approx(
        e.held_until.unwrap(),
        e.fetched_at.unwrap() + TRUST_MAX_AGE_S
    ));
    f.advance(TRUST_MAX_AGE_S - 3000.0);
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
}

#[test]
fn latest_hold_wins() {
    let f = fx();
    f.adopt(vec![("1", usage(), 0.0)], Some(900.0));
    f.adopt(vec![("1", usage(), 0.0)], Some(60.0));
    assert_eq!(f.entry("1").held_until, Some(f.now() + 60.0));
}

/// A setup-token header-probe reading refused for quota, its `resets_at`
/// `deadline_in` seconds from now.
fn rejected_reading(now: f64, deadline_in: f64, retry_after_s: Option<f64>) -> Value {
    let mut u = usage();
    u["rejected"] = json!({
        "retry_after_s": retry_after_s,
        "resets_at": oauth::iso_from_ts(now + deadline_in).unwrap(),
    });
    u["source"] = json!(oauth::USAGE_SOURCE_HEADERS);
    u
}

#[test]
fn rejection_deadline_carries_over_as_backoff() {
    let f = fx();
    let reading = rejected_reading(f.now(), 1800.0, Some(3600.0));
    assert_eq!(f.adopt(vec![("1", reading, 1800.0)], None), set(&["1"]));
    let e = f.entry("1");
    assert!(approx(e.backoff_until.unwrap(), f.now() + 1800.0));
    assert_eq!(e.last_error, None);
    assert_eq!(e.consecutive_failures, 0);
    f.advance(SERVE_TTL_S + 1.0);
    assert!(f.reserve(&["1"], false).is_empty());
    assert!(f.reserve(&["1"], true).is_empty());
    f.advance(1800.0);
    assert_eq!(keys(&f.reserve(&["1"], false)), set(&["1"]));
}

#[test]
fn rejection_without_retry_after_installs_no_backoff() {
    let f = fx();
    let reading = rejected_reading(f.now(), 1800.0, None);
    assert_eq!(
        f.adopt(vec![("1", reading.clone(), 0.0)], None),
        set(&["1"])
    );
    assert_eq!(f.entry("1").backoff_until, None);
    f.record(vec![("2", FetchRecord::success(Some(reading)))]);
    assert_eq!(f.entry("2").backoff_until, None);
}

#[test]
fn a_local_rejection_with_retry_after_backs_off() {
    let f = fx();
    let reading = rejected_reading(f.now(), 1800.0, Some(600.0));
    f.record(vec![("1", FetchRecord::success(Some(reading)))]);
    let e = f.entry("1");
    assert!(approx(e.backoff_until.unwrap(), f.now() + 600.0));
    assert_eq!(e.last_error, None);
}

#[test]
fn past_or_unadopted_rejection_leaves_backoff_alone() {
    let f = fx();
    f.adopt(
        vec![("1", rejected_reading(f.now(), -10.0, Some(3600.0)), 0.0)],
        None,
    );
    assert_eq!(f.entry("1").backoff_until, None);
    f.record(vec![("2", ok())]);
    f.advance(10.0);
    let older = rejected_reading(f.now(), 1800.0, Some(3600.0));
    assert!(f.adopt(vec![("2", older, 30.0)], None).is_empty());
    assert_eq!(f.entry("2").backoff_until, None);
}

#[test]
fn rejection_deadline_never_shortens_and_is_capped() {
    let f = fx();
    f.record(vec![("1", FetchRecord::failure("http-429", Some(4000.0)))]);
    let parked = f.entry("1").backoff_until.unwrap();
    assert!(parked > f.now() + 1800.0);
    f.adopt(
        vec![("1", rejected_reading(f.now(), 1800.0, Some(3600.0)), 0.0)],
        None,
    );
    assert_eq!(f.entry("1").backoff_until, Some(parked));
    f.adopt(
        vec![(
            "2",
            rejected_reading(f.now(), 10.0 * 86_400.0, Some(3600.0)),
            0.0,
        )],
        None,
    );
    assert!(approx(
        f.entry("2").backoff_until.unwrap(),
        f.now() + RETRY_AFTER_FLOOR_CAP_S
    ));
}

fn usage_resetting_in(now: f64, five_hour_s: f64, scoped_s: Option<f64>) -> Value {
    let mut u = json!({
        "five_hour": {"pct": 25.0, "resets_at": iso(now + five_hour_s)},
        "seven_day": {"pct": 10.0, "resets_at": iso(now + 86_400.0)},
    });
    if let Some(s) = scoped_s {
        u["scoped"] = json!([{"name": "Fable", "pct": 5.0, "resets_at": iso(now + s)}]);
    }
    u
}

#[test]
fn hold_stops_at_the_readings_earliest_reset() {
    let f = fx();
    let u = usage_resetting_in(f.now(), 300.0, None);
    f.adopt(vec![("1", u, 0.0)], Some(900.0));
    assert!(approx(f.entry("1").held_until.unwrap(), f.now() + 300.0));
    f.advance(300.0);
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
}

#[test]
fn a_scoped_windows_reset_caps_the_hold_too() {
    let f = fx();
    let u = usage_resetting_in(f.now(), 3000.0, Some(120.0));
    f.adopt(vec![("1", u, 0.0)], Some(900.0));
    assert!(approx(f.entry("1").held_until.unwrap(), f.now() + 120.0));
}

#[test]
fn the_cap_comes_from_the_reading_kept() {
    let f = fx();
    let local = usage_resetting_in(f.now(), 120.0, None);
    f.record(vec![("1", FetchRecord::success(Some(local)))]);
    let imported = usage_resetting_in(f.now(), 3000.0, None);
    assert!(f.adopt(vec![("1", imported, 30.0)], Some(900.0)).is_empty());
    assert!(approx(f.entry("1").held_until.unwrap(), f.now() + 120.0));
}

#[test]
fn a_reading_from_before_a_reset_is_not_held() {
    let f = fx();
    let u = usage_resetting_in(f.now(), -60.0, None);
    assert_eq!(f.adopt(vec![("1", u, 600.0)], Some(900.0)), set(&["1"]));
    assert_eq!(f.entry("1").held_until, None);
}

#[test]
fn zero_hold_lifts_an_existing_hold() {
    let f = fx();
    f.adopt(vec![("1", usage(), 0.0)], Some(900.0));
    f.adopt(vec![("1", usage(), 0.0)], Some(0.0));
    assert_eq!(f.entry("1").held_until, None);
    assert!(f.raw()["accounts"]["1"].get("heldUntil").is_none());
    f.advance(SERVE_TTL_S + 1.0);
    assert_eq!(keys(&f.reserve(&["1"], true)), set(&["1"]));
}

#[test]
fn no_hold_leaves_an_existing_hold_alone() {
    let f = fx();
    f.adopt(vec![("1", usage(), 0.0)], Some(900.0));
    f.adopt(vec![("1", usage(), 0.0)], None);
    assert_eq!(f.entry("1").held_until, Some(f.now() + 900.0));
}

#[test]
fn due_candidate_skips_a_held_slot() {
    let f = fx();
    f.adopt(vec![("1", usage(), 0.0), ("2", usage(), 0.0)], Some(600.0));
    let next = Some(f.now() + 60.0);
    f.plan("1", next, Some(60.0));
    f.plan("2", next, Some(60.0));
    f.advance(61.0);
    assert_eq!(due_candidate(&["1", "2"], &f.entries(), f.now()), None);
}

#[test]
fn a_claimed_fetch_still_records() {
    let f = fx();
    let claims = f.reserve(&["1"], true);
    f.adopt(vec![("1", usage(), 5.0)], Some(600.0));
    let local = json!({"five_hour": {"pct": 61.0}});
    assert_eq!(
        f.record_for(
            vec![("1", FetchRecord::success(Some(local.clone())))],
            &ident(),
            Some(&claims)
        ),
        set(&["1"])
    );
    assert_eq!(f.entry("1").last_good, Some(local));
}

#[test]
fn row_of_another_account_is_replaced() {
    let f = fx();
    f.record_for(vec![("2", ok())], &one("2", "old@x.com", ""), None);
    f.adopt(vec![("2", usage(), 0.0)], None);
    let raw = f.raw();
    let row = &raw["accounts"]["2"];
    assert_eq!(row["email"], "b@x.com");
    assert_eq!(row["organizationUuid"], "org-2");
}

#[test]
fn writes_stay_inside_the_sandbox() {
    let f = fx();
    let other = tempfile::tempdir().unwrap();
    let outside = UsageStore::new(&f.env, other.path());
    assert!(
        outside
            .record(&outcomes(vec![("1", ok())]), &ident(), None, None)
            .is_err()
    );
}
