//! Ports `tests/test_json_output.py`. The tests that drove the switcher
//! (`list_accounts`, `status`, `switch_to`) exercise the payload builders
//! here directly, with the data the switcher would have gathered.

use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::*;

const NOW: f64 = 1_700_000_000.0;

fn at(ts: f64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs_f64(ts)
}

/// `datetime.fromtimestamp(ts, timezone.utc).isoformat()`.
fn iso(ts: f64) -> String {
    oauth::iso_from_ts(ts).unwrap()
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}

fn to_json(usage: Value, fetched_at: Option<f64>) -> Value {
    Value::Object(usage_to_json(&obj(usage), fetched_at, at(NOW)))
}

fn from_json(usage: Value) -> Result<Value, ValueError> {
    usage_from_json(&usage, at(NOW)).map(Value::Object)
}

fn row(r: AccountRow<'_>) -> Value {
    Value::Object(account_row(&r, at(NOW)))
}

fn bare(number: i64, email: &str) -> AccountRow<'_> {
    AccountRow {
        number,
        email,
        ..Default::default()
    }
}

fn strip_reset_strings(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove("countdown");
            m.remove("clock");
            m.values_mut().for_each(strip_reset_strings);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_reset_strings),
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// usage_to_json

#[test]
fn usage_to_json_maps_keys_and_preserves_raw_reset() {
    let resets_at = iso(NOW + 4.0 * 3600.0 + 30.0);
    let (countdown, clock) = oauth::format_reset(&resets_at, at(NOW)).unwrap();
    let out = to_json(
        json!({
            "five_hour": {"pct": 25.0, "resets_at": resets_at, "countdown": "4h", "clock": "02:00"},
            "seven_day": {"pct": 16.0},
            "spend": {"used": 12.5, "limit": 300.0, "pct": 4.0, "currency": "USD",
                      "resets_at": resets_at},
        }),
        None,
    );
    assert_eq!(
        out["fiveHour"],
        json!({"pct": 25.0, "resetsAt": resets_at, "countdown": countdown, "clock": clock})
    );
    // seven_day had no reset: only pct, camelCased key.
    assert_eq!(out["sevenDay"], json!({"pct": 16.0}));
    assert_eq!(out["spend"]["used"], json!(12.5));
    assert_eq!(out["spend"]["resetsAt"], json!(resets_at));
}

#[test]
fn usage_to_json_projects_scoped_windows() {
    let resets_at = iso(NOW + 3.0 * 3600.0 + 30.0);
    let (countdown, clock) = oauth::format_reset(&resets_at, at(NOW)).unwrap();
    let out = to_json(
        json!({
            "five_hour": {"pct": 7.0},
            "scoped": [{"name": "Fable", "pct": 100.0, "resets_at": resets_at,
                        "countdown": "3h", "clock": "21:59"}],
        }),
        None,
    );
    assert_eq!(
        out["scoped"],
        json!([{"name": "Fable", "pct": 100.0, "resetsAt": resets_at,
                "countdown": countdown, "clock": clock}])
    );
}

/// A measurement served hours after its fetch still carries the countdown
/// frozen at fetch time; the projection derives the live value instead.
#[test]
fn usage_to_json_recomputes_countdown_from_resets_at() {
    let resets_at = iso(NOW + 2.5 * 3600.0);
    let out = to_json(
        json!({"seven_day": {"pct": 62.0, "resets_at": resets_at,
                             "countdown": "17h 0m", "clock": "stale-clock"}}),
        None,
    );
    assert!(
        out["sevenDay"]["countdown"]
            .as_str()
            .unwrap()
            .starts_with("2h")
    );
    assert_ne!(out["sevenDay"]["clock"], json!("stale-clock"));
}

#[test]
fn usage_to_json_falls_back_to_cached_strings_without_resets_at() {
    let out = to_json(
        json!({"seven_day": {"pct": 62.0, "countdown": "17h 0m", "clock": "15:59"}}),
        None,
    );
    assert_eq!(
        out["sevenDay"],
        json!({"pct": 62.0, "countdown": "17h 0m", "clock": "15:59"})
    );
}

#[test]
fn usage_to_json_falls_back_on_unparseable_resets_at() {
    let out = to_json(
        json!({"seven_day": {"pct": 62.0, "resets_at": "not-a-date",
                             "countdown": "17h 0m", "clock": "15:59"}}),
        None,
    );
    assert_eq!(out["sevenDay"]["countdown"], json!("17h 0m"));
    assert_eq!(out["sevenDay"]["clock"], json!("15:59"));
}

#[test]
fn usage_to_json_recomputes_spend_strings() {
    let resets_at = iso(NOW + 2.0 * 3600.0 + 30.0);
    let (countdown, clock) = oauth::format_reset(&resets_at, at(NOW)).unwrap();
    let out = to_json(
        json!({"spend": {"used": 1.0, "limit": 10.0, "pct": 10.0, "currency": "USD",
                         "resets_at": resets_at, "countdown": "stale", "clock": "stale-clock"}}),
        None,
    );
    assert_eq!(out["spend"]["countdown"], json!(countdown));
    assert_eq!(out["spend"]["clock"], json!(clock));
}

#[test]
fn usage_to_json_adds_pace_fields_when_fetched_at_given() {
    // 1 day of the week elapsed, 50% used: far ahead of the ~14% expected.
    let resets_at = iso(NOW + 6.0 * 86400.0);
    let out = to_json(
        json!({"seven_day": {"pct": 50.0, "resets_at": resets_at}}),
        Some(NOW),
    );
    let week = &out["sevenDay"];
    assert_eq!(week["aheadOfPace"], json!(true));
    assert_eq!(week["expectedPct"], json!(14.3));
    assert!(week.get("projectedExhaustionAt").is_some());
    assert_eq!(week["willLastToReset"], json!(false));
}

#[test]
fn usage_to_json_pace_fields_on_scoped_windows() {
    let resets_at = iso(NOW + 6.0 * 86400.0);
    let out = to_json(
        json!({"scoped": [{"name": "Fable", "pct": 50.0, "resets_at": resets_at}]}),
        Some(NOW),
    );
    assert_eq!(out["scoped"][0]["aheadOfPace"], json!(true));
}

#[test]
fn usage_to_json_five_hour_never_gets_pace_fields() {
    let resets_at = iso(NOW + 4.0 * 3600.0);
    let out = to_json(
        json!({"five_hour": {"pct": 90.0, "resets_at": resets_at}}),
        Some(NOW),
    );
    assert!(out["fiveHour"].get("aheadOfPace").is_none());
    assert!(out["fiveHour"].get("expectedPct").is_none());
}

#[test]
fn usage_to_json_no_pace_fields_without_fetched_at() {
    let resets_at = iso(NOW + 6.0 * 86400.0);
    let out = to_json(
        json!({"seven_day": {"pct": 50.0, "resets_at": resets_at}}),
        None,
    );
    assert!(out["sevenDay"].get("aheadOfPace").is_none());
}

#[test]
fn usage_to_json_no_pace_fields_within_suppression_window() {
    let resets_at = iso(NOW + 7.0 * 86400.0 - 3600.0);
    let out = to_json(
        json!({"seven_day": {"pct": 50.0, "resets_at": resets_at}}),
        Some(NOW),
    );
    assert!(out["sevenDay"].get("aheadOfPace").is_none());
}

// ---------------------------------------------------------------------------
// usage_fields, error_envelope

#[test]
fn usage_fields_variants() {
    let usage = json!({"five_hour": {"pct": 1.0}});
    let (status, out) = usage_fields(Some(Decision::Usage(&usage)), None, at(NOW));
    assert_eq!(status, "ok");
    assert_eq!(
        Value::Object(out.unwrap()),
        json!({"fiveHour": {"pct": 1.0}})
    );
    for (sentinel, want) in [
        (USAGE_NO_CREDENTIALS, "no_credentials"),
        ("no credentials", "no_credentials"),
        (USAGE_TOKEN_EXPIRED, "token_expired"),
        (USAGE_API_KEY, "api_key"),
        (USAGE_KEYCHAIN_UNAVAILABLE, "keychain_unavailable"),
        (USAGE_RELOGIN_REQUIRED, "relogin_required"),
        (USAGE_FOREIGN_CREDENTIAL, "foreign_credential"),
    ] {
        assert_eq!(
            usage_fields(Some(Decision::Sentinel(sentinel)), None, at(NOW)),
            (want, None)
        );
    }
    assert_eq!(usage_fields(None, None, at(NOW)), ("unavailable", None));
}

#[test]
fn error_envelope_shape() {
    assert_eq!(
        error_envelope("SwitchError", "boom"),
        json!({"schemaVersion": SCHEMA_VERSION, "error": {"type": "SwitchError", "message": "boom"}})
    );
    // json.dumps(error_envelope(ValueError("boom")))
    assert_eq!(
        pyjson::dumps(&error_envelope("ValueError", "boom")),
        r#"{"schemaVersion": 1, "error": {"type": "ValueError", "message": "boom"}}"#
    );
}

// ---------------------------------------------------------------------------
// account_row: optional fields

#[test]
fn account_row_includes_alias_when_set() {
    let r = row(AccountRow {
        active: true,
        alias: "dev",
        ..bare(1, "a@x.com")
    });
    assert_eq!(r["alias"], json!("dev"));
    assert!(row(bare(1, "a@x.com")).get("alias").is_none());
}

#[test]
fn account_row_login_expiry_when_known() {
    let r = row(AccountRow {
        login_expires_at: Some("2026-10-08T01:06:36Z"),
        ..bare(1, "a@x.com")
    });
    assert_eq!(r["loginExpiresAt"], json!("2026-10-08T01:06:36Z"));
    assert!(row(bare(1, "a@x.com")).get("loginExpiresAt").is_none());
}

#[test]
fn unavailable_row_names_its_failure_and_retry() {
    let r = row(AccountRow {
        last_error: Some("http-429"),
        backoff_until: Some(1_800_000_000.0),
        ..bare(2, "b@example.com")
    });
    assert_eq!(r["usageStatus"], json!("unavailable"));
    assert_eq!(r["usageError"], json!("http-429"));
    assert_eq!(r["usageRetryAt"], json!("2027-01-15T08:00:00Z"));
}

#[test]
fn lapsed_backoff_leaves_only_the_error() {
    let r = row(AccountRow {
        last_error: Some("timeout"),
        ..bare(2, "b@example.com")
    });
    assert_eq!(r["usageError"], json!("timeout"));
    assert!(r.get("usageRetryAt").is_none());
}

#[test]
fn no_failure_adds_nothing() {
    let r = row(bare(2, "b@example.com"));
    assert!(r.get("usageError").is_none());
    assert!(r.get("usageRetryAt").is_none());
}

/// A served measurement or a sentinel already says what the row is; a
/// failure left over from an earlier pass would only contradict it.
#[test]
fn explained_rows_do_not_repeat_an_old_failure() {
    let usage = json!({"five_hour": {"pct": 5.0}});
    for entry in [
        Decision::Usage(&usage),
        Decision::Sentinel(USAGE_TOKEN_EXPIRED),
        Decision::Sentinel(USAGE_NO_CREDENTIALS),
    ] {
        let r = row(AccountRow {
            usage_entry: Some(entry),
            usage_fetched_at: Some(1_800_000_000.0),
            last_error: Some("http-429"),
            backoff_until: Some(1_800_000_000.0),
            ..bare(2, "b@example.com")
        });
        assert!(r.get("usageError").is_none());
        assert!(r.get("usageRetryAt").is_none());
    }
}

#[test]
fn disabled_and_fallback_are_present_only_when_set() {
    let plain = row(bare(1, "a@example.com"));
    assert!(plain.get("disabled").is_none());
    assert!(plain.get("fallback").is_none());
    let r = row(AccountRow {
        disabled: true,
        fallback: true,
        ..bare(2, "b@example.com")
    });
    assert_eq!(r["disabled"], json!(true));
    assert_eq!(r["fallback"], json!(true));
}

#[test]
fn threshold_is_present_only_when_set() {
    assert!(row(bare(1, "a@x.com")).get("threshold").is_none());
    let r = row(AccountRow {
        policy: AccountPolicy {
            threshold: Some(85.0),
            priority: 0,
        },
        ..bare(1, "a@x.com")
    });
    assert_eq!(r["threshold"], json!(85.0));
}

// ---------------------------------------------------------------------------
// Golden rows: byte-identical to Python's json.dumps(account_row(...)), with
// `oauth.format_reset` patched to return ("<CD>", "<CLK>") there.

const GOLDEN_FULL_ROW: &str = r#"{"number": 2, "email": "b@example.com", "organizationName": "Org", "organizationUuid": "org-uuid", "isOrganization": true, "active": false, "usageStatus": "ok", "usage": {"fiveHour": {"pct": 25.0, "countdown": "4h", "clock": "02:00"}, "sevenDay": {"pct": 50.0, "resetsAt": "2023-11-20T22:13:20+00:00", "countdown": "<CD>", "clock": "<CLK>", "expectedPct": 14.3, "aheadOfPace": true, "projectedExhaustionAt": "2023-11-15T22:13:20Z", "willLastToReset": false}, "spend": {"used": 12.5, "limit": 300.0, "pct": 4.0, "currency": "USD", "countdown": "1d 2h", "clock": "Jan 2 03:04"}, "scoped": [{"pct": 100.0, "resetsAt": "2023-11-20T22:13:20+00:00", "countdown": "<CD>", "clock": "<CLK>", "expectedPct": 14.3, "aheadOfPace": true, "projectedExhaustionAt": "2023-11-14T22:13:20Z", "willLastToReset": false, "name": "Fable", "probeAfter": "2023-11-15T00:00:00+00:00"}], "source": "headers", "rejected": {"retryAfterS": 60, "resetsAt": null}}, "alias": "dev", "disabled": true, "threshold": 85.0, "loginExpiresAt": "2026-10-08T01:06:36Z", "plan": {"label": "Max 20x", "tier": "default_claude_max_20x", "organizationType": "claude_max", "billingType": "stripe", "subscriptionStatus": "active", "planDisplayName": "Max", "expired": false, "fetchedAt": "2023-11-14T22:13:20Z"}, "usageFetchedAt": "2023-11-14T22:13:20Z", "usageAgeSeconds": 123.5}"#;

const GOLDEN_SENTINEL_ROW: &str = r#"{"number": 1, "email": "a@x.com", "organizationName": "", "organizationUuid": "", "isOrganization": false, "active": true, "usageStatus": "token_expired", "usage": null, "lastGoodUsage": {"fiveHour": {"pct": 25.0}}, "lastGoodFetchedAt": "2023-11-14T21:06:40Z", "lastGoodAgeSeconds": 4000.0}"#;

const GOLDEN_UNAVAILABLE_ROW: &str = r#"{"number": 1, "email": "a@x.com", "organizationName": "", "organizationUuid": "", "isOrganization": false, "active": true, "usageStatus": "unavailable", "usage": null, "lastGoodUsage": {"fiveHour": {"pct": null}}, "lastGoodFetchedAt": "2023-11-14T21:06:40Z", "lastGoodAgeSeconds": 4000.0, "usageError": "http-429", "usageRetryAt": "2023-11-14T23:13:20Z"}"#;

#[test]
fn full_row_matches_python_byte_for_byte() {
    let resets = "2023-11-20T22:13:20+00:00";
    let usage = json!({
        "five_hour": {"pct": 25.0, "countdown": "4h", "clock": "02:00"},
        "seven_day": {"pct": 50.0, "resets_at": resets, "countdown": "x", "clock": "y"},
        "spend": {"used": 12.5, "limit": 300.0, "pct": 4.0, "currency": "USD",
                  "countdown": "1d 2h", "clock": "Jan 2 03:04"},
        "scoped": [{"name": "Fable", "pct": 100.0, "resets_at": resets,
                    "probe_after": "2023-11-15T00:00:00+00:00"}],
        "source": "headers",
        "rejected": {"retry_after_s": 60, "resets_at": null},
    });
    let plan = json!({"plan": {"tier": "default_claude_max_20x", "organizationType": "claude_max",
                               "billingType": "stripe", "subscriptionStatus": "active",
                               "planDisplayName": "Max"},
                      "fetchedAt": 1_700_000_000.75});
    let got = row(AccountRow {
        number: 2,
        email: "b@example.com",
        org_name: "Org",
        org_uuid: "org-uuid",
        active: false,
        usage_entry: Some(Decision::Usage(&usage)),
        usage_fetched_at: Some(NOW),
        usage_age_s: Some(123.456),
        alias: "dev",
        disabled: true,
        policy: AccountPolicy {
            threshold: Some(85.0),
            priority: 0,
        },
        login_expires_at: Some("2026-10-08T01:06:36Z"),
        subscription_plan: Some(&plan),
        last_error: Some("timeout"),
        backoff_until: Some(NOW),
        ..Default::default()
    });
    let (cd, clk) = oauth::format_reset(resets, at(NOW)).unwrap();
    let want = GOLDEN_FULL_ROW.replace("<CD>", &cd).replace("<CLK>", &clk);
    assert_eq!(pyjson::dumps(&got), want);
}

#[test]
fn null_usage_rows_match_python_byte_for_byte() {
    let last_good = json!({"five_hour": {"pct": 25.0}});
    let base = AccountRow {
        active: true,
        usage_fetched_at: Some(NOW - 4000.0),
        usage_age_s: Some(4000.04),
        last_good_usage: Some(&last_good),
        last_error: Some("http-429"),
        backoff_until: Some(NOW + 3600.0),
        ..bare(1, "a@x.com")
    };
    let sentinel = row(AccountRow {
        usage_entry: Some(Decision::Sentinel(USAGE_TOKEN_EXPIRED)),
        ..base.clone()
    });
    assert_eq!(pyjson::dumps(&sentinel), GOLDEN_SENTINEL_ROW);

    let no_figure = json!({"five_hour": {"pct": null}});
    let unavailable = row(AccountRow {
        last_good_usage: Some(&no_figure),
        ..base
    });
    assert_eq!(pyjson::dumps(&unavailable), GOLDEN_UNAVAILABLE_ROW);
}

#[test]
fn usage_from_json_matches_python_byte_for_byte() {
    let resets = "2099-01-01T05:00:00+00:00";
    let back = from_json(json!({
        "fiveHour": {"pct": 3, "resetsAt": resets},
        "spend": {"pct": 1, "used": 2, "limit": 3, "currency": "USD"},
        "scoped": [{"pct": 0, "name": "F", "probeAfter": "2099-01-01T04:00:00Z"}],
        "rejected": {"retryAfterS": 5},
        "source": "headers",
    }))
    .unwrap();
    let (cd, clk) = oauth::format_reset(resets, at(NOW)).unwrap();
    let want = r#"{"five_hour": {"pct": 3.0, "countdown": "<CD>", "clock": "<CLK>", "resets_at": "2099-01-01T05:00:00+00:00"}, "spend": {"pct": 1.0, "used": 2.0, "limit": 3.0, "currency": "USD"}, "scoped": [{"name": "F", "pct": 0.0, "probe_after": "2099-01-01T04:00:00Z"}], "rejected": {"retry_after_s": 5, "resets_at": null}, "source": "headers"}"#
        .replace("<CD>", &cd)
        .replace("<CLK>", &clk);
    assert_eq!(pyjson::dumps(&back), want);
}

// ---------------------------------------------------------------------------
// usage_from_json

fn internal() -> Value {
    json!({
        "five_hour": {"pct": 12.0, "resets_at": "2099-01-01T05:00:00+00:00"},
        "seven_day": {"pct": 40.0, "resets_at": "2099-01-07T00:00:00+00:00"},
        "spend": {"used": 5.0, "limit": 50.0, "pct": 10.0, "currency": "USD",
                  "resets_at": "2099-02-01T00:00:00+00:00"},
        "scoped": [{"name": "Fable", "pct": 30.0, "resets_at": "2099-01-07T00:00:00+00:00"}],
    })
}

#[test]
fn usage_from_json_round_trips_what_the_api_measured() {
    let mut back = from_json(to_json(internal(), Some(NOW))).unwrap();
    // Pace fields are dropped; countdown/clock are rebuilt from resets_at.
    for key in ["five_hour", "seven_day", "spend"] {
        assert!(back[key].get("countdown").is_some() && back[key].get("clock").is_some());
    }
    assert!(back["scoped"][0].get("countdown").is_some());
    strip_reset_strings(&mut back);
    assert_eq!(back, internal());
}

/// An imported setup-token reading must still read as partial or refused on
/// the other machine, not as a healthy endpoint reading.
#[test]
fn header_probe_reading_keeps_its_source_and_rejection() {
    let internal = json!({
        "five_hour": {"pct": 5.0},
        "rejected": {"retry_after_s": 60.0, "resets_at": "2099-01-01T05:00:00+00:00"},
        "source": oauth::USAGE_SOURCE_HEADERS,
    });
    let exported = to_json(internal.clone(), None);
    assert_eq!(exported["source"], json!("headers"));
    assert_eq!(
        exported["rejected"],
        json!({"retryAfterS": 60.0, "resetsAt": "2099-01-01T05:00:00+00:00"})
    );
    let mut back = from_json(exported).unwrap();
    strip_reset_strings(&mut back);
    assert_eq!(back, internal);
    let none: &[&str] = &[];
    assert_eq!(oauth::account_headroom(Some(&back), none), Some(0.0));
    let partial = from_json(json!({"fiveHour": {"pct": 5}, "source": "headers"})).unwrap();
    assert_eq!(oauth::account_headroom(Some(&partial), none), None);
}

/// Without it the importing machine would ask Fable again on its next poll,
/// where the reading's own machine does not.
#[test]
fn a_spent_fable_row_keeps_its_probe_pause() {
    let internal = json!({
        "seven_day": {"pct": 40.0},
        "scoped": [{"name": "Fable", "pct": 100.0,
                    "resets_at": "2099-01-01T05:00:00+00:00",
                    "probe_after": "2099-01-01T04:00:00+00:00"}],
        "source": oauth::USAGE_SOURCE_HEADERS,
    });
    let exported = to_json(internal, None);
    assert_eq!(
        exported["scoped"][0]["probeAfter"],
        json!("2099-01-01T04:00:00+00:00")
    );
    let back = from_json(exported).unwrap();
    assert_eq!(
        back["scoped"][0]["probe_after"],
        json!("2099-01-01T04:00:00+00:00")
    );
    // A row with room carries no such field.
    let roomy = to_json(json!({"scoped": [{"name": "Fable", "pct": 40.0}]}), None);
    assert!(roomy["scoped"][0].get("probeAfter").is_none());
}

#[test]
fn an_unreadable_probe_pause_is_refused() {
    for bad in [json!(5), json!("soon"), json!("")] {
        let err = from_json(json!({"scoped": [{"name": "Fable", "pct": 100, "probeAfter": bad}]}))
            .unwrap_err();
        assert!(err.0.contains("probeAfter"), "{err}");
    }
}

#[test]
fn a_window_without_a_reset_keeps_its_pct() {
    assert_eq!(
        from_json(json!({"fiveHour": {"pct": 3}})).unwrap(),
        json!({"five_hour": {"pct": 3.0}})
    );
}

/// `list --json` emits `"pct": null` for a window reported without a figure;
/// `cswap import-usage` must read that document back.
#[test]
fn a_window_without_a_figure_round_trips() {
    for (window, key, other) in [
        ("five_hour", "fiveHour", "seven_day"),
        ("seven_day", "sevenDay", "five_hour"),
    ] {
        for resets_at in [None, Some("2099-01-01T05:00:00+00:00")] {
            let mut internal = json!({
                window: {"pct": null},
                other: {"pct": 40.0, "resets_at": "2099-01-07T00:00:00+00:00"},
            });
            if let Some(r) = resets_at {
                internal[window]["resets_at"] = json!(r);
            }
            let exported = to_json(internal.clone(), Some(NOW));
            assert_eq!(exported[key]["pct"], Value::Null);
            let mut back = from_json(exported).unwrap();
            strip_reset_strings(&mut back);
            assert_eq!(back, internal);
        }
    }
}

/// Python also refuses `{"fiveHour": {"pct": NaN}}`; a JSON value cannot
/// hold a NaN, so that case cannot arise here.
#[test]
fn malformed_usage_is_refused() {
    for usage in [
        Value::Null,
        json!({}),
        json!({"fiveHour": {"pct": "12"}}),
        json!({"fiveHour": {"pct": -1}}),
        json!({"fiveHour": {"pct": true}}),
        json!({"fiveHour": {}}),
        json!({"fiveHour": {"pct": null, "resetsAt": "next tuesday"}}),
        json!({"spend": {"pct": null, "used": 1, "limit": 2, "currency": "USD"}}),
        json!({"scoped": [{"name": "Fable", "pct": null}]}),
        // A header probe never reports a window without a figure.
        json!({"fiveHour": {"pct": null}, "sevenDay": {"pct": 5}, "source": "headers"}),
        json!({"sevenDay": {"pct": 1, "resetsAt": "next tuesday"}}),
        json!({"spend": {"pct": 1, "used": 1, "currency": "USD"}}),
        json!({"scoped": [{"pct": 1}]}),
        json!({"scoped": {"name": "Fable", "pct": 1}}),
        json!({"source": "headers"}),
        json!({"rejected": "yes"}),
        json!({"rejected": {"retryAfterS": "30"}}),
    ] {
        assert!(from_json(usage.clone()).is_err(), "{usage}");
    }
}

// ---------------------------------------------------------------------------
// list payload

#[test]
fn empty_list_payload_shape() {
    assert_eq!(
        empty_list_payload(),
        json!({"schemaVersion": SCHEMA_VERSION, "activeAccountNumber": null, "accounts": []})
    );
}

#[test]
fn list_payload_reports_the_active_row_and_additive_warnings() {
    let rows = vec![
        account_row(
            &AccountRow {
                active: true,
                ..bare(1, "a@x.com")
            },
            at(NOW),
        ),
        account_row(&bare(2, "b@x.com"), at(NOW)),
    ];
    let p = list_payload(rows.clone(), &[], &[], &[]);
    assert_eq!(p["schemaVersion"], json!(1));
    assert_eq!(p["activeAccountNumber"], json!(1));
    assert_eq!(p["accounts"].as_array().unwrap().len(), 2);
    for key in [
        "duplicateAccountWarnings",
        "lockstepUsageWarnings",
        "unclaimedCredentials",
    ] {
        assert!(p.get(key).is_none());
    }

    let p = list_payload(
        rows,
        &["dup".into()],
        &["lock".into()],
        &["z.json".into(), "a.json".into()],
    );
    assert_eq!(p["duplicateAccountWarnings"], json!(["dup"]));
    assert_eq!(p["lockstepUsageWarnings"], json!(["lock"]));
    assert_eq!(p["unclaimedCredentials"], json!(["a.json", "z.json"]));
}

#[test]
fn list_payload_without_an_active_row() {
    let p = list_payload(
        vec![account_row(&bare(2, "b@x.com"), at(NOW))],
        &[],
        &[],
        &[],
    );
    assert_eq!(p["activeAccountNumber"], Value::Null);
}

/// JSON serves last-good only while decision-grade: a script keying on
/// `usageStatus == "ok"` must never act on arbitrarily old data.
#[test]
fn stale_usage_is_decision_gated_in_rows() {
    for (age_s, want) in [(100.0, "ok"), (4000.0, "unavailable")] {
        let entry = UsageEntry {
            last_good: Some(json!({"five_hour": {"pct": 25.0}})),
            fetched_at: Some(NOW - age_s),
            age_s: Some(age_s),
            last_error: Some("timeout".into()),
            backoff_until: Some(NOW + 60.0),
            ..Default::default()
        };
        let r = row(AccountRow {
            active: true,
            ..bare(1, "a@x.com")
        }
        .with_entry(&entry, NOW));
        assert_eq!(r["usageStatus"], json!(want));
        if want == "ok" {
            assert_eq!(r["usage"]["fiveHour"]["pct"], json!(25.0));
            assert_eq!(r["usageAgeSeconds"], json!(age_s));
            assert!(r.get("lastGoodUsage").is_none());
        } else {
            assert_eq!(r["usage"], Value::Null);
            assert!(r.get("usageFetchedAt").is_none());
            assert_eq!(r["lastGoodUsage"]["fiveHour"]["pct"], json!(25.0));
            assert_eq!(r["lastGoodAgeSeconds"], json!(age_s));
            assert!(r["lastGoodFetchedAt"].as_str().unwrap().ends_with('Z'));
            assert_eq!(r["usageError"], json!("timeout"));
            assert!(r["usageRetryAt"].as_str().unwrap().ends_with('Z'));
        }
    }
}

#[test]
fn a_lapsed_backoff_is_withheld_by_with_entry() {
    let entry = UsageEntry {
        last_error: Some("timeout".into()),
        backoff_until: Some(NOW - 1.0),
        ..Default::default()
    };
    let r = row(bare(1, "a@x.com").with_entry(&entry, NOW));
    assert_eq!(r["usageError"], json!("timeout"));
    assert!(r.get("usageRetryAt").is_none());
}

// ---------------------------------------------------------------------------
// status payload

#[test]
fn status_no_active_and_unmanaged() {
    assert_eq!(
        status_payload_no_active(),
        json!({"schemaVersion": SCHEMA_VERSION, "active": null})
    );
    assert_eq!(
        status_payload_unmanaged("test@example.com")["active"],
        json!({"email": "test@example.com", "managed": false})
    );
}

#[test]
fn status_managed_with_a_reading() {
    let entry = UsageEntry {
        last_good: Some(json!({"five_hour": {"pct": 25.0, "resets_at": "2026-01-01T00:00:00Z"}})),
        fetched_at: Some(NOW),
        age_s: Some(0.0),
        ..Default::default()
    };
    let p = status_payload_managed(
        &ManagedStatus {
            number: 1,
            email: "test@example.com",
            org_name: "",
            org_uuid: "",
            alias: "dev",
            entry: &entry,
            total_managed_accounts: 2,
        },
        at(NOW),
    );
    let active = &p["active"];
    assert_eq!(active["number"], json!(1));
    assert_eq!(active["managed"], json!(true));
    assert_eq!(active["usageStatus"], json!("ok"));
    assert_eq!(
        active["usage"]["fiveHour"]["resetsAt"],
        json!("2026-01-01T00:00:00Z")
    );
    assert_eq!(active["alias"], json!("dev"));
    assert_eq!(p["totalManagedAccounts"], json!(2));
}

#[test]
fn status_managed_includes_display_grade_last_good() {
    let entry = UsageEntry {
        last_good: Some(json!({"five_hour": {"pct": 25.0}})),
        fetched_at: Some(NOW - 4000.0),
        age_s: Some(4000.0),
        last_error: Some("http-429".into()),
        backoff_until: Some(NOW + 3600.0),
        ..Default::default()
    };
    let p = status_payload_managed(
        &ManagedStatus {
            number: 1,
            email: "test@example.com",
            org_name: "",
            org_uuid: "",
            alias: "",
            entry: &entry,
            total_managed_accounts: 2,
        },
        at(NOW),
    );
    let active = &p["active"];
    assert_eq!(active["usageStatus"], json!("unavailable"));
    assert_eq!(active["usage"], Value::Null);
    assert_eq!(active["lastGoodUsage"]["fiveHour"]["pct"], json!(25.0));
    assert_eq!(active["lastGoodAgeSeconds"], json!(4000.0));
    assert_eq!(active["usageError"], json!("http-429"));
    assert!(active["usageRetryAt"].as_str().unwrap().ends_with('Z'));
    assert!(active.get("alias").is_none());
}

// ---------------------------------------------------------------------------
// switch payloads

#[test]
fn switch_result_reports_a_real_switch() {
    let p = switch_result(
        account_ref(Some(1), "test@example.com"),
        account_ref(Some(2), "account2@example.com"),
        "direct",
        vec![],
    );
    assert_eq!(p["switched"], json!(true));
    assert_eq!(p["strategy"], json!("direct"));
    assert_eq!(p["reason"], json!("switched"));
    assert_eq!(p["from"], json!({"number": 1, "email": "test@example.com"}));
    assert_eq!(
        p["to"],
        json!({"number": 2, "email": "account2@example.com"})
    );
    assert_eq!(
        p["message"],
        json!("Switched to Account-2 (account2@example.com)")
    );
    assert_eq!(p["warnings"], json!([]));
    assert_eq!(
        pyjson::dumps(&p),
        r#"{"schemaVersion": 1, "switched": true, "from": {"number": 1, "email": "test@example.com"}, "to": {"number": 2, "email": "account2@example.com"}, "strategy": "direct", "reason": "switched", "message": "Switched to Account-2 (account2@example.com)", "warnings": []}"#
    );
}

#[test]
fn switch_result_onto_the_same_identity_is_already_active() {
    let r = account_ref(Some(1), "test@example.com");
    let p = switch_result(r.clone(), r, "direct", vec!["w".into()]);
    assert_eq!(p["switched"], json!(false));
    assert_eq!(p["reason"], json!("already-active"));
    assert_eq!(
        p["message"],
        json!("Already on Account-1 (test@example.com)")
    );
    assert_eq!(p["warnings"], json!(["w"]));
}

#[test]
fn switch_from_an_unmanaged_account_has_a_null_number() {
    let p = switch_result(
        account_ref(None, "test@example.com"),
        account_ref(Some(2), "account2@example.com"),
        "direct",
        vec![],
    );
    assert_eq!(p["switched"], json!(true));
    assert_eq!(
        p["from"],
        json!({"number": null, "email": "test@example.com"})
    );
}

/// Every `switched: false` payload reports `from == to`.
#[test]
fn switch_noop_defaults_from_to_to() {
    let here = account_ref(Some(1), "test@example.com");
    let p = switch_noop(
        "sequential",
        "only-one-account",
        "Only one account",
        None,
        Some(here.clone()),
        vec![],
    );
    assert_eq!(p["switched"], json!(false));
    assert_eq!(p["reason"], json!("only-one-account"));
    assert_eq!(p["from"], here);
    assert_eq!(p["to"], here);

    let unmanaged = account_ref(None, "test@example.com");
    let p = switch_noop(
        "sequential",
        "unmanaged-account",
        "x",
        Some(unmanaged.clone()),
        None,
        vec![],
    );
    assert_eq!(p["from"], unmanaged);
    assert_eq!(p["to"], Value::Null);
}
