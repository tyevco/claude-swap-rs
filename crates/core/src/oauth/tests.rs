//! Ports `tests/test_oauth.py` and `tests/test_oauth_weekly_only.py`. Requests
//! go to a loopback fake server; nothing reaches the network. Tests that
//! exercise modules not yet ported (the usage store, the switcher's notes,
//! the menu bar and TUI renderings, the auto-switch engine) stay with those
//! modules.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use log::Level;
use serde_json::json;

use super::*;
use crate::http::fake::{FakeServer, Recorded, Reply};
use crate::{Platform, testlog};

const NO_MODELS: &[&str] = &[];
/// The sandbox clock: 2026-01-01T00:00:00Z.
const NOW: f64 = 1_767_225_600.0;

struct T {
    _tmp: tempfile::TempDir,
    env: Env,
}

fn setup() -> T {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux);
    assert_eq!(epoch_secs(env.clock.now()), NOW);
    T { _tmp: tmp, env }
}

impl T {
    fn client(&self, server: &FakeServer) -> OAuthClient {
        OAuthClient::with_origin(&self.env, &server.origin, Some(Duration::from_millis(400)))
    }
    fn now(&self) -> SystemTime {
        self.env.clock.now()
    }
}

fn at(ts: f64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs_f64(ts)
}

fn iso(ts: f64) -> String {
    iso_from_ts(ts).unwrap()
}

fn ts(iso: &str) -> f64 {
    parse_isoformat(iso).unwrap().timestamp().unwrap()
}

fn hdrs(status: u16, pairs: &[(&str, &str)]) -> Reply {
    Reply::with_headers(status, pairs.iter().map(|(k, v)| (*k, *v)), b"{}")
}

fn hdrs_owned(status: u16, pairs: &[(String, String)]) -> Reply {
    Reply::with_headers(status, pairs.iter().cloned(), b"{}")
}

fn usage_body(v: Value) -> Reply {
    Reply::json(200, &v)
}

fn unused_port_origin() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!("http://127.0.0.1:{port}")
}

fn warnings() -> Vec<String> {
    testlog::at(Level::Warn)
}

fn at_least(level: Level) -> Vec<String> {
    testlog::records()
        .into_iter()
        .filter(|r| r.level <= level)
        .map(|r| r.message)
        .collect()
}

// ---------------------------------------------------------------------------
// Credentials.

#[test]
fn extract_access_token_reads_only_a_present_token() {
    assert_eq!(
        extract_access_token(r#"{"claudeAiOauth": {"accessToken": "sk-test-token"}}"#).as_deref(),
        Some("sk-test-token")
    );
    assert_eq!(extract_access_token(r#"{"claudeAiOauth": {}}"#), None);
    assert_eq!(extract_access_token("not-json"), None);
    assert_eq!(extract_access_token(""), None);
}

#[test]
fn fingerprint_is_stable_across_access_token_rotation() {
    let a = r#"{"claudeAiOauth": {"accessToken": "sk-old", "refreshToken": "rt-1"}}"#;
    let b =
        r#"{"claudeAiOauth": {"accessToken": "sk-new", "refreshToken": "rt-1", "expiresAt": 5}}"#;
    assert_eq!(credential_fingerprint(a), credential_fingerprint(b));
    let c = r#"{"claudeAiOauth": {"refreshToken": "rt-2"}}"#;
    assert_ne!(credential_fingerprint(a), credential_fingerprint(c));
}

#[test]
fn fingerprint_falls_back_to_full_content() {
    let api_key = "sk-ant-api03-xyz";
    let setup = r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat01-abc"}}"#;
    assert!(credential_fingerprint(api_key).is_some());
    assert!(credential_fingerprint(setup).is_some());
    assert_ne!(
        credential_fingerprint(api_key),
        credential_fingerprint(setup)
    );
    assert!(
        credential_fingerprint(r#"{"claudeAiOauth": {"refreshToken": "rt-1"}}"#)
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(
        credential_fingerprint("raw-token")
            .unwrap()
            .starts_with("sha256-full:")
    );
    assert_eq!(credential_fingerprint(""), None);
    // The Python version's digest, byte for byte.
    assert_eq!(
        credential_fingerprint("raw-token").unwrap(),
        format!("sha256-full:{}", sha256_hex(b"raw-token"))
    );
}

#[test]
fn access_token_fingerprint_hashes_the_access_token() {
    let fp = access_token_fingerprint(r#"{"claudeAiOauth": {"accessToken": "a"}}"#).unwrap();
    assert_eq!(fp, format!("sha256-at:{}", sha256_hex(b"a")));
    assert_eq!(access_token_fingerprint(r#"{"claudeAiOauth": {}}"#), None);
}

#[test]
fn login_expiry_is_reported_as_iso_utc() {
    let creds =
        r#"{"claudeAiOauth": {"accessToken": "sk-x", "refreshTokenExpiresAt": 1791421596865}}"#;
    assert_eq!(
        login_expires_at_iso(creds).as_deref(),
        Some("2026-10-08T01:06:36Z")
    );
    assert_eq!(login_expires_at_epoch(creds), Some(1791421596.865));
    for creds in [
        "",
        "not json",
        r#"{"claudeAiOauth": {"accessToken": "sk-x"}}"#,
        r#"{"claudeAiOauth": {"refreshTokenExpiresAt": "soon"}}"#,
        r#"{"claudeAiOauth": {"refreshTokenExpiresAt": true}}"#,
        r#"{"claudeAiOauth": {"refreshTokenExpiresAt": 0}}"#,
        r#"{"other": {}}"#,
    ] {
        assert_eq!(login_expires_at_iso(creds), None, "{creds}");
    }
}

#[test]
fn login_expiry_is_told_within_a_week() {
    assert_eq!(login_time_left(None, false, NOW), None);
    assert_eq!(login_time_left(Some(NOW + 100.0), true, NOW), None);
    assert_eq!(login_time_left(Some(NOW + 8.0 * 86400.0), false, NOW), None);
    assert_eq!(login_time_left(Some(NOW - 5.0), false, NOW), Some(0.0));
    let in_5d12h = Some(NOW + 5.0 * 86400.0 + 12.0 * 3600.0);
    assert_eq!(
        format_login_expiry(in_5d12h, false, NOW, false).as_deref(),
        Some("re-login in 5d 12h")
    );
    assert_eq!(
        format_login_expiry(in_5d12h, false, NOW, true).as_deref(),
        Some("re-login in 5d")
    );
    assert_eq!(
        format_login_expiry(Some(NOW), false, NOW, false).as_deref(),
        Some("re-login needed")
    );
    assert!(
        login_expiry_clock(NOW + 3.0 * 86400.0, NOW)
            .unwrap()
            .contains(':')
    );
}

#[test]
fn setup_token_shape() {
    let o = |v: Value| v.as_object().unwrap().clone();
    assert!(is_setup_token(Some(&o(
        json!({"accessToken": "t", "scopes": ["user:inference"]})
    ))));
    assert!(!is_setup_token(Some(&o(json!({
        "accessToken": "t", "refreshToken": "r", "scopes": ["user:inference"],
    })))));
    assert!(!is_setup_token(Some(&o(json!({
        "accessToken": "t", "scopes": ["user:inference", "user:profile"],
    })))));
    // Unknown provenance: keep the endpoint's answer, don't spend quota.
    assert!(!is_setup_token(Some(&o(json!({"accessToken": "t"})))));
    assert!(!is_setup_token(None));
}

#[test]
fn token_status_summarises_state() {
    let expires = (NOW + 90.0 * 60.0) * 1000.0;
    let creds = json!({"claudeAiOauth": {
        "accessToken": "old-access", "refreshToken": "old-refresh", "expiresAt": expires as i64,
    }})
    .to_string();
    let status = build_token_status(&creds, at(NOW)).unwrap();
    assert!(
        status.contains("oauth: fresh, refresh token yes"),
        "{status}"
    );
    assert!(status.contains("in 1h 30m"), "{status}");
    assert!(!status.contains("old-access"));
    let creds = r#"{"claudeAiOauth": {"accessToken": "a", "refreshToken": "r"}}"#;
    assert_eq!(
        build_token_status(creds, at(NOW)).as_deref(),
        Some("oauth: unknown expiry, refresh token yes")
    );
    let expired = json!({"claudeAiOauth": {"accessToken": "a", "expiresAt": 1}}).to_string();
    assert!(
        build_token_status(&expired, at(NOW))
            .unwrap()
            .starts_with("oauth: expired, refresh token no")
    );
}

#[test]
fn expiry_has_a_five_minute_buffer() {
    let ms = |s: f64| json!((s * 1000.0) as i64);
    assert!(is_oauth_token_expired(Some(&ms(NOW + 299.0)), at(NOW)));
    assert!(is_oauth_token_expired(Some(&ms(NOW + 300.0)), at(NOW)));
    assert!(!is_oauth_token_expired(Some(&ms(NOW + 301.0)), at(NOW)));
    assert!(!is_oauth_token_expired(Some(&json!("soon")), at(NOW)));
    assert!(!is_oauth_token_expired(None, at(NOW)));
}

// ---------------------------------------------------------------------------
// Windows and headroom.

fn headroom(usage: Value, models: &[&str]) -> Option<f64> {
    account_headroom(Some(&usage), models)
}

#[test]
fn headroom_is_the_binding_windows() {
    assert_eq!(
        headroom(
            json!({"five_hour": {"pct": 80.0}, "seven_day": {"pct": 20.0}}),
            NO_MODELS
        ),
        Some(20.0)
    );
    assert_eq!(
        headroom(
            json!({"five_hour": {"pct": 10.0}, "seven_day": {"pct": 95.0}}),
            NO_MODELS
        ),
        Some(5.0)
    );
    assert_eq!(
        headroom(json!({"five_hour": {"pct": 40.0}}), NO_MODELS),
        Some(60.0)
    );
    assert_eq!(
        headroom(json!({"five_hour": {"pct": 100.0}}), NO_MODELS),
        Some(0.0)
    );
    // Pay-as-you-go credits must not drive rate-limit headroom.
    assert_eq!(
        headroom(
            json!({"spend": {"pct": 99.0}, "five_hour": {"pct": 10.0}}),
            NO_MODELS
        ),
        Some(90.0)
    );
    assert_eq!(headroom(json!({"spend": {"pct": 50.0}}), NO_MODELS), None);
    assert_eq!(headroom(json!({}), NO_MODELS), None);
    assert_eq!(account_headroom(None, NO_MODELS), None);
    assert_eq!(headroom(json!("no credentials"), NO_MODELS), None);
    assert_eq!(
        headroom(json!({"five_hour": {"pct": null}}), NO_MODELS),
        None
    );
}

#[test]
fn headroom_folds_in_named_models() {
    let u = json!({"five_hour": {"pct": 10.0}, "scoped": [{"name": "Fable", "pct": 100.0}]});
    assert_eq!(headroom(u, NO_MODELS), Some(90.0));
    let u = json!({"five_hour": {"pct": 10.0}, "scoped": [{"name": "Fable", "pct": 95.0}]});
    assert_eq!(headroom(u, &["Fable"]), Some(5.0));
    let u = json!({
        "five_hour": {"pct": 1.0}, "seven_day": {"pct": 40.0},
        "scoped": [{"name": "Fable", "pct": 100.0}],
    });
    assert_eq!(headroom(u, &["Fable"]), Some(0.0));
    assert_eq!(
        headroom(
            json!({"scoped": [{"name": "Fable", "pct": 70.0}]}),
            &["fable"]
        ),
        Some(30.0)
    );
    let u = json!({"five_hour": {"pct": 10.0}, "scoped": [{"name": "Opus", "pct": 100.0}]});
    assert_eq!(headroom(u, &["Fable"]), Some(90.0));
    let u = json!({
        "five_hour": {"pct": 10.0},
        "scoped": [
            {"name": "Fable", "pct": 30.0}, {"name": "Opus", "pct": 95.0}, {"name": "Haiku", "pct": 50.0},
        ],
    });
    assert_eq!(headroom(u, &["Fable", "Opus", "Sonnet"]), Some(5.0));
    for name in ["Opus", "Sonnet", "Haiku"] {
        assert_eq!(
            headroom(json!({"scoped": [{"name": name, "pct": 100.0}]}), &[name]),
            Some(0.0)
        );
    }
    assert_eq!(
        headroom(
            json!({"scoped": [{"name": "Opus", "pct": 100.0}]}),
            &["Fable"]
        ),
        None
    );
    let u = json!({
        "five_hour": {"pct": 10.0},
        "scoped": [{"name": "Fable", "pct": 30.0}, {"name": "Sonnet", "pct": 97.0}],
    });
    assert_eq!(headroom(u.clone(), &["all"]), Some(3.0));
    assert_eq!(headroom(u, &["ALL"]), Some(3.0));
}

#[test]
fn relevant_windows_carry_labels_pcts_and_resets() {
    let u = json!({
        "five_hour": {"pct": 80.0, "resets_at": "2026-07-10T12:00:00Z"},
        "seven_day": {"pct": 20.0},
        "scoped": [{"name": "Fable", "pct": 95.0, "resets_at": "2026-07-12T09:00:00Z"}],
    });
    assert_eq!(
        relevant_windows(Some(&u), &["Fable"]),
        vec![
            Window::new("5h", 80.0, Some("2026-07-10T12:00:00Z")),
            Window::new("7d", 20.0, None),
            Window::new("Fable", 95.0, Some("2026-07-12T09:00:00Z")),
        ]
    );
    let u = json!({"five_hour": {"pct": 10.0}, "scoped": [{"name": "Fable", "pct": 99.0}]});
    assert_eq!(
        relevant_windows(Some(&u), NO_MODELS),
        vec![Window::new("5h", 10.0, None)]
    );
    assert!(relevant_windows(None, NO_MODELS).is_empty());
    assert!(relevant_windows(Some(&json!("no credentials")), NO_MODELS).is_empty());
}

#[test]
fn a_partial_header_reading_is_unknown_not_95_headroom() {
    let h = USAGE_SOURCE_HEADERS;
    let u = json!({"five_hour": {"pct": 5.0}, "source": h});
    assert!(relevant_windows(Some(&u), NO_MODELS).is_empty());
    assert_eq!(account_headroom(Some(&u), NO_MODELS), None);

    // An Ultra account has no 5h window, and its probe carries no 5h header.
    let u = json!({"seven_day": {"pct": 88.0}, "source": h});
    assert_eq!(
        relevant_windows(Some(&u), NO_MODELS),
        vec![Window::new("7d", 88.0, None)]
    );
    assert_eq!(headroom(u.clone(), NO_MODELS), Some(12.0));
    assert_eq!(headroom(u.clone(), &["Fable"]), None);
    assert_eq!(headroom(u, &["all"]), None);
    let u = json!({"seven_day": {"pct": 10.0}, "scoped": [{"name": "Fable", "pct": 70.0}], "source": h});
    assert_eq!(headroom(u, &["Fable"]), Some(30.0));

    // The endpoint's own partial answers keep their meaning.
    assert_eq!(
        headroom(json!({"five_hour": {"pct": 5.0}}), NO_MODELS),
        Some(95.0)
    );
    assert_eq!(
        headroom(
            json!({"five_hour": {"pct": 5.0}, "seven_day": {"pct": 60.0}, "source": h}),
            NO_MODELS
        ),
        Some(40.0)
    );
}

#[test]
fn fable_switching_needs_the_fable_window() {
    let h = USAGE_SOURCE_HEADERS;
    let base = json!({"five_hour": {"pct": 5.0}, "seven_day": {"pct": 10.0}, "source": h});
    assert_eq!(headroom(base.clone(), &["Fable"]), None);
    let mut with_fable = base;
    with_fable["scoped"] = json!([{"name": "Fable", "pct": 70.0}]);
    assert_eq!(headroom(with_fable.clone(), &["fable"]), Some(30.0));
    assert_eq!(headroom(with_fable.clone(), &["Fable", "Opus"]), None);
    assert_eq!(headroom(with_fable.clone(), &["all"]), None);
    assert_eq!(headroom(with_fable, NO_MODELS), Some(90.0));
}

#[test]
fn a_rejection_binds_even_on_a_partial_reading() {
    let resets_at = "2030-01-01T00:00:00+00:00";
    let u = json!({
        "five_hour": {"pct": 5.0},
        "rejected": {"retry_after_s": 60.0, "resets_at": resets_at},
        "source": USAGE_SOURCE_HEADERS,
    });
    assert_eq!(
        relevant_windows(Some(&u), NO_MODELS),
        vec![Window::new("rejected", 100.0, Some(resets_at))]
    );
    assert_eq!(headroom(u.clone(), &["Fable"]), Some(0.0));
    assert_eq!(
        poll_policy::limiting_reset_ts(Some(&u), NO_MODELS),
        Some(ts(resets_at))
    );
}

// ---------------------------------------------------------------------------
// Reset strings.

#[test]
fn format_reset_countdown_and_clock() {
    let (countdown, clock) = format_reset(&iso(NOW + 2.0 * 3600.0 + 15.0 * 60.0), at(NOW)).unwrap();
    assert_eq!(countdown, "2h 15m");
    assert!(!clock.is_empty() && clock.contains(':'));
    let (_, clock) = format_reset(&iso(NOW + 2.0 * 86400.0), at(NOW)).unwrap();
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    assert!(months.iter().any(|m| clock.contains(m)), "{clock}");
    let (countdown, _) = format_reset(&iso(NOW + 45.0 * 60.0), at(NOW)).unwrap();
    assert_eq!(countdown, "45m");
    assert_eq!(
        format_reset("2026-01-01T00:00:00", at(NOW)),
        Err(PyError::TypeError)
    );
    assert_eq!(format_reset("soon", at(NOW)), Err(PyError::ValueError));
    assert_eq!(format_countdown(-5.0), "0m");
    assert_eq!(
        format_countdown(5.0 * 86400.0 + 12.0 * 3600.0 + 59.0),
        "5d 12h"
    );
}

#[test]
fn isoformat_reads_python_and_api_spellings() {
    for s in [
        "2026-01-01T00:00:00+00:00",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:00.000000+00:00",
        "2026-01-01 01:00:00+01:00",
        "2026-01-01T00:00+00:00",
        "2026-01-01T01:00:00+0100",
    ] {
        assert_eq!(ts(s), NOW, "{s}");
    }
    assert_eq!(iso(NOW), "2026-01-01T00:00:00+00:00");
    assert_eq!(iso(NOW + 0.5), "2026-01-01T00:00:00.500000+00:00");
    assert!(parse_isoformat("2026-13-45").is_none());
    assert!(matches!(
        parse_isoformat("2026-01-01"),
        Some(IsoTime::Naive(_))
    ));
}

#[test]
fn a_window_passes_from_its_reset_instant_on() {
    let passed = |s: f64| window_reset_passed(Some(&json!({"resets_at": iso(NOW + s)})), at(NOW));
    // The boundary Claude Code 2.1.332 uses: a window is current only while
    // its reset lies ahead.
    assert!(passed(-43.0 * 3600.0));
    assert!(passed(0.0));
    assert!(!passed(1.0));
    assert!(!passed(3.0 * 86400.0));
    assert!(window_reset_passed(
        Some(&json!({"resets_at": "2020-01-01T00:00:00Z"})),
        at(NOW)
    ));
    assert!(!window_reset_passed(
        Some(&json!({"resets_at": "2999-01-01T00:00:00Z"})),
        at(NOW)
    ));
    for w in [
        Value::Null,
        json!({}),
        json!({"pct": 5.0}),
        json!({"resets_at": null}),
        json!({"resets_at": "not-a-date"}),
        json!({"resets_at": 1774267200}),
        // No UTC offset: format_reset cannot place it either.
        json!({"resets_at": "2020-01-01T00:00:00"}),
        // The fetch-time strings alone say nothing about now.
        json!({"pct": 5.0, "clock": "15:59", "countdown": "0m"}),
    ] {
        assert!(!window_reset_passed(Some(&w), at(NOW)), "{w}");
    }
    assert!(!window_reset_passed(None, at(NOW)));
}

#[test]
fn fresh_reset_strings_fall_back_to_the_cached_ones() {
    let w = json!({"resets_at": iso(NOW + 3600.0), "countdown": "stale", "clock": "x"});
    assert_eq!(
        fresh_reset_strings(w.as_object().unwrap(), at(NOW))
            .unwrap()
            .0,
        "1h 0m"
    );
    let w = json!({"resets_at": "bad", "countdown": "5m", "clock": "15:30"});
    assert_eq!(
        fresh_reset_strings(w.as_object().unwrap(), at(NOW)),
        Some(("5m".into(), "15:30".into()))
    );
    let w = json!({"clock": "15:30"});
    assert_eq!(
        fresh_reset_strings(w.as_object().unwrap(), at(NOW)),
        Some(("?".into(), "15:30".into()))
    );
    assert_eq!(
        fresh_reset_strings(json!({"pct": 1}).as_object().unwrap(), at(NOW)),
        None
    );
}

// ---------------------------------------------------------------------------
// The usage endpoint.

fn fetch_with(t: &T, reply: Reply) -> (Option<Value>, FakeServer) {
    let server = FakeServer::start(move |_| reply.clone());
    let usage = t.client(&server).fetch_usage("sk-test-token");
    (usage, server)
}

#[test]
fn fetch_usage_success() {
    let t = setup();
    let future = iso(NOW + 3600.0);
    let (usage, server) = fetch_with(
        &t,
        usage_body(json!({
            "five_hour": {"utilization": 22.0, "resets_at": future},
            "seven_day": {"utilization": 61.0, "resets_at": future},
        })),
    );
    let usage = usage.unwrap();
    assert_eq!(usage["five_hour"]["pct"], 22.0);
    assert_eq!(usage["seven_day"]["pct"], 61.0);
    assert_eq!(usage["five_hour"]["countdown"], "1h 0m");
    let [req] = server.requests().try_into().unwrap();
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, "/api/oauth/usage");
    assert_eq!(req.header("authorization"), Some("Bearer sk-test-token"));
    assert_eq!(req.header("anthropic-beta"), Some(OAUTH_BETA_HEADER));
    assert_eq!(req.header("user-agent"), Some("claude-swap/1.0"));
}

#[test]
fn fetch_usage_failures_are_none() {
    let t = setup();
    let client = OAuthClient::with_origin(&t.env, &unused_port_origin(), None);
    assert_eq!(client.fetch_usage("sk-test-token"), None);
    let (usage, _) = fetch_with(&t, Reply::raw(200, b"{}"));
    assert_eq!(usage, None);
}

#[test]
fn an_http_error_is_logged_with_its_detail_at_debug() {
    let t = setup();
    testlog::capture();
    let (usage, _) = fetch_with(&t, Reply::raw(429, b""));
    assert_eq!(usage, None);
    let text = testlog::text();
    assert!(text.contains("Usage fetch failed"));
    assert!(text.contains("<HTTPError 429>"));
}

#[test]
fn a_null_reset_keeps_the_pct_without_strings() {
    let t = setup();
    let (usage, _) = fetch_with(
        &t,
        usage_body(json!({
            "five_hour": {"utilization": 0.0, "resets_at": null},
            "seven_day": {"utilization": 100.0, "resets_at": iso(NOW + 22.0 * 3600.0)},
        })),
    );
    let usage = usage.unwrap();
    assert_eq!(usage["five_hour"], json!({"pct": 0.0}));
    assert_eq!(usage["seven_day"]["pct"], 100.0);
    assert!(usage["seven_day"].get("clock").is_some());
    assert!(usage["seven_day"].get("countdown").is_some());
}

fn built(data: Value) -> Option<Value> {
    build_usage_result(&data, at(NOW)).unwrap()
}

#[test]
fn extra_usage_becomes_spend_only_when_complete() {
    let windows = json!({
        "five_hour": {"utilization": 22.0, "resets_at": null},
        "seven_day": {"utilization": 61.0, "resets_at": null},
    });
    let with = |eu: Value| {
        let mut d = windows.clone();
        d["extra_usage"] = eu;
        built(d).unwrap()
    };
    let u = with(json!({
        "is_enabled": true, "used_credits": 72900, "monthly_limit": 500000,
        "utilization": 14.58, "currency": "USD",
    }));
    assert_eq!(u["five_hour"]["pct"], 22.0);
    assert_eq!(
        u["spend"],
        json!({"used": 729.0, "limit": 5000.0, "pct": 14.58, "currency": "USD"})
    );
    for eu in [
        json!({"is_enabled": true, "used_credits": 72900, "monthly_limit": null, "utilization": null, "currency": "USD"}),
        json!({"is_enabled": true, "used_credits": null, "monthly_limit": 500000, "utilization": 14.58}),
        json!({"is_enabled": false, "used_credits": 72900, "monthly_limit": 500000, "utilization": 14.58}),
    ] {
        let u = with(eu);
        assert_eq!(u["five_hour"]["pct"], 22.0);
        assert_eq!(u["seven_day"]["pct"], 61.0);
        assert!(u.get("spend").is_none());
    }
    assert_eq!(
        with(
            json!({"is_enabled": true, "used_credits": 100, "monthly_limit": 200, "utilization": 1})
        )["spend"]["currency"],
        "USD"
    );
}

#[test]
fn weekly_scoped_limits_surface_by_model_name() {
    let future = iso(NOW + 3.0 * 3600.0);
    let u = built(json!({
        "five_hour": {"utilization": 7.0, "resets_at": null},
        "seven_day": {"utilization": 72.0, "resets_at": null},
        "seven_day_opus": null,
        "limits": [
            {"kind": "session", "group": "session", "percent": 7, "resets_at": null, "scope": null, "is_active": false},
            {"kind": "weekly_all", "group": "weekly", "percent": 72, "resets_at": null, "scope": null, "is_active": false},
            {"kind": "weekly_scoped", "group": "weekly", "percent": 100, "severity": "critical",
             "resets_at": future, "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null},
             "is_active": true},
        ],
    }))
    .unwrap();
    let scoped = u["scoped"].as_array().unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0]["name"], "Fable");
    assert_eq!(scoped[0]["pct"], 100.0);
    assert_eq!(scoped[0]["resets_at"], future.as_str());
    assert_eq!(scoped[0]["countdown"], "3h 0m");
    assert!(scoped[0].get("clock").is_some());
    let u = built(json!({"five_hour": {"utilization": 22.0, "resets_at": null}})).unwrap();
    assert!(u.get("scoped").is_none());
}

// test_oauth_weekly_only.py: an absent window is not a zero reading; an
// unreadable one fails the reading.

const LONG_LIVED: &str = r#"{"claudeAiOauth": {"accessToken": "test-access", "refreshToken": "test-refresh", "expiresAt": 4102444800000, "scopes": ["user:profile", "user:inference", "user:sessions:claude_code"]}}"#;

fn weekly_fetch(t: &T, reply: Reply) -> UsageOutcome {
    let server = FakeServer::start(move |r| {
        assert_eq!(r.path, "/api/oauth/usage");
        reply.clone()
    });
    t.client(&server).try_fetch_usage_for_account(
        "2",
        "weekly@example.com",
        LONG_LIVED,
        false,
        FetchOptions::default(),
    )
}

#[test]
fn an_absent_five_hour_window_is_a_limit_the_account_does_not_have() {
    let t = setup();
    for (five_hour, present) in [
        (Some(json!({"utilization": 10.0})), true),
        (Some(Value::Null), false),
        (None, false),
        // `{}` stays absent: a compatibility exception.
        (Some(json!({})), false),
    ] {
        let mut payload = json!({"seven_day": {"utilization": 25.0}});
        if let Some(f) = five_hour {
            payload["five_hour"] = f;
        }
        let outcome = weekly_fetch(&t, usage_body(payload));
        assert_eq!(outcome.error, None);
        let usage = outcome.usage.unwrap();
        assert_eq!(usage["seven_day"]["pct"], 25.0);
        assert_eq!(usage.get("five_hour").is_some(), present);
        assert_eq!(account_headroom(Some(&usage), NO_MODELS), Some(75.0));
    }
}

#[test]
fn an_account_without_a_reading_has_no_usage() {
    let t = setup();
    for payload in [json!({}), json!({"five_hour": null, "seven_day": null})] {
        let outcome = weekly_fetch(&t, usage_body(payload));
        assert_eq!((outcome.error, outcome.usage), (None, None));
    }
    let outcome = weekly_fetch(&t, Reply::Stall(Duration::from_secs(2)));
    assert_eq!(outcome.error.as_deref(), Some("timeout"));
    assert_eq!(outcome.usage, None);
}

#[test]
fn an_unreadable_window_fails_the_whole_reading() {
    let t = setup();
    for window in ["five_hour", "seven_day"] {
        for broken in [
            "false",
            "0",
            "\"\"",
            "[]",
            "[\"0\"]",
            "true",
            "\"50\"",
            r#"{"resets_at": null}"#,
            r#"{"utilization": "0"}"#,
            r#"{"utilization": false}"#,
            r#"{"utilization": NaN}"#,
            r#"{"utilization": Infinity}"#,
            r#"{"utilization": 1e400}"#,
            r#"{"utilization": -1}"#,
        ] {
            let other = if window == "five_hour" {
                "seven_day"
            } else {
                "five_hour"
            };
            let body = format!(r#"{{"{other}": {{"utilization": 10.0}}, "{window}": {broken}}}"#);
            let outcome = weekly_fetch(&t, Reply::raw(200, body.as_bytes()));
            assert_eq!(
                outcome.error.as_deref(),
                Some("bad-response"),
                "{window}: {broken}"
            );
            assert_eq!(outcome.usage, None);
        }
    }
}

#[test]
fn a_window_without_a_utilization_figure_is_unknown_not_absent() {
    let t = setup();
    for (window, other, label) in [
        ("five_hour", "seven_day", "7d"),
        ("seven_day", "five_hour", "5h"),
    ] {
        for resets_at in [None, Some("2099-01-01T05:00:00+00:00")] {
            let mut reported = json!({"utilization": null});
            if let Some(r) = resets_at {
                reported["resets_at"] = r.into();
            }
            let outcome = weekly_fetch(
                &t,
                usage_body(json!({window: reported, other: {"utilization": 10.0}})),
            );
            assert_eq!(outcome.error, None);
            let usage = outcome.usage.unwrap();
            let entry = &usage[window];
            assert!(entry["pct"].is_null());
            assert_eq!(entry.get("resets_at").and_then(Value::as_str), resets_at);
            assert_eq!(
                entry.get("countdown").is_some() && entry.get("clock").is_some(),
                resets_at.is_some()
            );
            assert_eq!(usage[other], json!({"pct": 10.0}));
            assert_eq!(account_headroom(Some(&usage), NO_MODELS), Some(90.0));
            let labels: Vec<_> = relevant_windows(Some(&usage), NO_MODELS)
                .into_iter()
                .map(|w| w.label)
                .collect();
            assert_eq!(labels, vec![label]);
        }
    }
    let outcome = weekly_fetch(
        &t,
        usage_body(json!({"five_hour": {"utilization": null}, "seven_day": null})),
    );
    assert_eq!(outcome.usage, Some(json!({"five_hour": {"pct": null}})));
    assert_eq!(account_headroom(outcome.usage.as_ref(), NO_MODELS), None);
}

#[test]
fn an_over_limit_reading_is_retained_without_clamping() {
    let t = setup();
    let outcome = weekly_fetch(&t, usage_body(json!({"seven_day": {"utilization": 105.0}})));
    assert_eq!(outcome.usage.as_ref().unwrap()["seven_day"]["pct"], 105.0);
    assert_eq!(
        account_headroom(outcome.usage.as_ref(), NO_MODELS),
        Some(-5.0)
    );
}

// ---------------------------------------------------------------------------
// Error classification.

fn status(code: u16, headers: &[(&str, &str)], body: Option<&[u8]>) -> FetchError {
    FetchError::Status(Response {
        status: code,
        headers: Headers::from_pairs(headers.iter().copied()),
        body: body.map(<[u8]>::to_vec).ok_or(TransportError {
            stage: Stage::AwaitingReply,
            cause: Cause::Network,
            name: "IncompleteRead".into(),
        }),
    })
}

const ORG: &str = "oauth_not_allowed_for_organization";

fn org_body() -> Vec<u8> {
    serde_json::to_vec(&json!({"error": {"details": {"error_code": ORG}}})).unwrap()
}

#[test]
fn classify_http_codes_and_retry_after() {
    for code in [429, 500, 401] {
        assert_eq!(
            classify_usage_error(&status(code, &[], None)).0,
            format!("http-{code}")
        );
    }
    let org = org_body();
    for (code, body, kind) in [
        (403, Some(org.as_slice()), ORG),
        (401, Some(org.as_slice()), "http-401"),
        (403, None, "http-403"),
        (403, Some(b"<html>forbidden</html>".as_slice()), "http-403"),
        (403, Some(br#"{"error": "x"}"#.as_slice()), "http-403"),
    ] {
        let e = status(code, &[("Retry-After", "7")], body);
        assert_eq!(classify_usage_error(&e), (kind.to_owned(), Some(7.0)));
    }
    assert_eq!(
        classify_usage_error(&status(429, &[("Retry-After", "30")], None)),
        ("http-429".into(), Some(30.0))
    );
    assert_eq!(
        classify_usage_error(&status(
            429,
            &[("Retry-After", "Fri, 04 Jul 2026 12:00:00 GMT")],
            None
        ))
        .1,
        None
    );
    assert_eq!(
        classify_usage_error(&status(429, &[("Retry-After", "-5")], None)).1,
        Some(0.0)
    );
    assert_eq!(
        classify_usage_error(&status(429, &[], None)),
        ("http-429".into(), None)
    );
}

#[test]
fn classify_transport_and_other_failures() {
    let transport = |stage, cause| {
        FetchError::Transport(TransportError {
            stage,
            cause,
            name: "x".into(),
        })
    };
    assert_eq!(
        classify_usage_error(&transport(Stage::AwaitingReply, Cause::Timeout)).0,
        "timeout"
    );
    assert_eq!(
        classify_usage_error(&transport(Stage::Sending, Cause::Timeout)).0,
        "timeout"
    );
    assert_eq!(
        classify_usage_error(&transport(Stage::NotSent, Cause::Network)).0,
        "network"
    );
    // Only a certificate the client refused is tls-cert.
    assert_eq!(
        classify_usage_error(&transport(Stage::NotSent, Cause::TlsCert)),
        ("tls-cert".into(), None)
    );
    assert_eq!(
        classify_usage_error(&FetchError::BadResponse("x".into())).0,
        "bad-response"
    );
    assert_eq!(
        classify_usage_error(&FetchError::Py(PyError::ValueError)).0,
        "ValueError"
    );
}

// ---------------------------------------------------------------------------
// The request log.

const LOG_TOKEN: &str = "sk-ant-oat01-secret";

fn log_tag() -> String {
    sha256_hex(LOG_TOKEN.as_bytes())[..12].to_owned()
}

fn rate_body() -> Vec<u8> {
    serde_json::to_vec(
        &json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Slow down"}}),
    )
    .unwrap()
}

fn logged_request(t: &T, reply: Reply) -> (Vec<String>, Result<Value, FetchError>) {
    let server = FakeServer::start(move |_| reply.clone());
    testlog::capture();
    let result = t
        .client(&server)
        .request_usage_data(LOG_TOKEN, true, Some("7"));
    (testlog::at(Level::Info), result)
}

#[test]
fn a_successful_request_logs_one_line() {
    let t = setup();
    let reply = Reply::with_headers(
        200,
        [("request-id", "req_ok"), ("cf-ray", "9a8b7c6d-xy")],
        br#"{"ok": 1}"#,
    );
    let (lines, result) = logged_request(&t, reply);
    assert_eq!(result.unwrap(), json!({"ok": 1}));
    let [line] = lines.try_into().unwrap();
    for part in [
        "http-200".to_owned(),
        log_tag(),
        "slot 7".into(),
        format!("pid {}", std::process::id()),
        "request-id req_ok".into(),
        "cf-ray 9a8b7c6d-xy".into(),
    ] {
        assert!(line.contains(&part), "{line} lacks {part}");
    }
    assert!(!line.contains(LOG_TOKEN));
}

#[test]
fn a_failed_request_logs_one_line_without_its_body() {
    let t = setup();
    let cases = [
        (
            Reply::with_headers(
                429,
                [
                    ("request-id", "req_abc forged"),
                    ("X-Request-Id", "xr_1"),
                    ("Retry-After", "3600"),
                ],
                &rate_body(),
            ),
            vec![
                "http-429",
                "request-id req_abc",
                "x-request-id xr_1",
                "retry-after 3600",
            ],
            vec!["rate_limit_error", "Slow down"],
        ),
        (
            Reply::with_headers(500, [("request-id", "req_5")], &rate_body()),
            vec!["http-500", "request-id req_5"],
            vec!["rate_limit_error", "retry-after"],
        ),
        (
            Reply::Stall(Duration::from_secs(2)),
            vec!["TimeoutError"],
            vec![],
        ),
    ];
    for (reply, present, absent) in cases {
        let (lines, result) = logged_request(&t, reply);
        assert!(result.is_err());
        let [line] = lines.try_into().unwrap();
        assert!(line.contains(&log_tag()) && !line.contains(LOG_TOKEN) && !line.contains('\n'));
        assert!(present.iter().all(|p| line.contains(p)), "{line}");
        assert!(!absent.iter().any(|a| line.contains(a)), "{line}");
    }
}

#[test]
fn a_header_cannot_forge_a_log_line() {
    assert_eq!(log_safe(Some("req_abc\nforged")), "req_abcforged");
    assert_eq!(log_safe(Some(&"x".repeat(100))).len(), 64);
    assert_eq!(log_safe(None), "");
}

#[test]
fn the_request_log_is_opt_in() {
    let t = setup();
    let server = FakeServer::start(|_| Reply::raw(200, br#"{"ok": 1}"#));
    testlog::capture();
    assert_eq!(
        t.client(&server)
            .request_usage_data(LOG_TOKEN, false, None)
            .unwrap(),
        json!({"ok": 1})
    );
    assert!(testlog::records().is_empty());
}

#[test]
fn the_request_log_leaves_the_outcome_unchanged() {
    let t = setup();
    for (reply, error, retry) in [
        (
            Reply::with_headers(429, [("Retry-After", "3600")], &rate_body()),
            "http-429",
            Some(3600.0),
        ),
        (Reply::raw(403, &org_body()), ORG, None),
    ] {
        let server = FakeServer::start(move |_| reply.clone());
        testlog::capture();
        let outcome = t.client(&server).try_fetch_usage_for_account(
            "1",
            "a@b.c",
            &valid_credentials("old-access", "old-refresh"),
            false,
            FetchOptions {
                request_log: true,
                ..Default::default()
            },
        );
        assert_eq!(
            (outcome.error.as_deref(), outcome.retry_after_s),
            (Some(error), retry)
        );
        assert!(testlog::text().contains("slot 1"));
    }
}

// ---------------------------------------------------------------------------
// Token refresh.

fn refresh_credentials() -> String {
    json!({"claudeAiOauth": {
        "accessToken": "old-access", "refreshToken": "old-refresh", "expiresAt": 0,
        "scopes": ["user:profile", "user:inference", "user:sessions:claude_code"],
    }})
    .to_string()
}

fn token_reply() -> Reply {
    Reply::json(
        200,
        &json!({"access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 3600}),
    )
}

fn refresh_with(t: &T, reply: Reply) -> (RefreshOutcome, FakeServer) {
    let server = FakeServer::start(move |_| reply.clone());
    let outcome = t
        .client(&server)
        .try_refresh_oauth_credentials(&refresh_credentials(), REFRESH_TIMEOUT);
    (outcome, server)
}

#[test]
fn refresh_sends_the_grant() {
    let t = setup();
    let (outcome, server) = refresh_with(&t, token_reply());
    assert!(outcome.credentials.is_some());
    let [req] = server.requests().try_into().unwrap();
    assert_eq!(
        (req.method.as_str(), req.path.as_str()),
        ("POST", "/v1/oauth/token")
    );
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(req.header("user-agent"), Some("claude-swap/1.0"));
    let body = req.json();
    assert_eq!(body["grant_type"], "refresh_token");
    assert_eq!(body["refresh_token"], "old-refresh");
    assert_eq!(body["client_id"], OAUTH_CLIENT_ID);
    assert!(body.get("scope").is_none());
    assert_eq!(
        String::from_utf8(req.body).unwrap(),
        format!(
            r#"{{"grant_type": "refresh_token", "refresh_token": "old-refresh", "client_id": "{OAUTH_CLIENT_ID}"}}"#
        )
    );
}

#[test]
fn a_successful_refresh_rotates_the_credential() {
    let t = setup();
    let reply = Reply::json(
        200,
        &json!({
            "access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 3600,
            "scope": "user:profile user:inference",
        }),
    );
    let (outcome, _) = refresh_with(&t, reply);
    assert_eq!(outcome.error, None);
    let creds = outcome.credentials.unwrap();
    let rotated: Value = serde_json::from_str(&creds).unwrap();
    let o = &rotated["claudeAiOauth"];
    assert_eq!(o["accessToken"], "new-access");
    assert_eq!(o["refreshToken"], "new-refresh");
    assert_eq!(o["expiresAt"], json!((NOW as i64 + 3600) * 1000));
    assert_eq!(o["scopes"], json!(["user:profile", "user:inference"]));
    // Written as Python's json.dumps writes it, keys in their order.
    assert!(creds.starts_with(r#"{"claudeAiOauth": {"accessToken": "new-access", "refreshToken": "new-refresh", "expiresAt": "#));
    assert_eq!(outcome.token_account, None);
}

fn http_error(code: u16, body: &[u8]) -> Reply {
    Reply::raw(code, body)
}

#[test]
fn refresh_verdicts() {
    let t = setup();
    for (code, body, kind) in [
        (
            400,
            br#"{"error": "invalid_grant"}"#.as_slice(),
            "invalid_grant",
        ),
        (
            400,
            br#"{"error": "invalid_grant", "error_description": "revoked"}"#,
            "invalid_grant",
        ),
        (401, br#"{"error": "invalid_client"}"#, "invalid_client"),
        (400, br#"{"error": "temporarily_unavailable"}"#, "transient"),
        // A marker only inside another envelope is not a section 5.2 error.
        (
            400,
            br#"{"error": "server_error", "detail": "log mentions invalid_grant"}"#,
            "transient",
        ),
        (400, b"<html>oops</html>", "transient"),
        (500, br#"{"error": "invalid_grant"}"#, "transient"),
    ] {
        let (outcome, _) = refresh_with(&t, http_error(code, body));
        assert_eq!(outcome.credentials, None);
        assert_eq!(
            outcome.error.as_deref(),
            Some(kind),
            "{code} {}",
            String::from_utf8_lossy(body)
        );
    }
    let server = FakeServer::start(|_| http_error(400, br#"{"error": "invalid_grant"}"#));
    assert_eq!(
        t.client(&server)
            .refresh_oauth_credentials(&refresh_credentials()),
        None
    );
}

#[test]
fn refresh_structural_guard() {
    let t = setup();
    let server = FakeServer::start(|_| token_reply());
    let c = t.client(&server);
    let out = |creds: &str| {
        c.try_refresh_oauth_credentials(creds, REFRESH_TIMEOUT)
            .error
            .unwrap()
    };
    assert_eq!(
        out(r#"{"claudeAiOauth": {"accessToken": "a"}}"#),
        "no_refresh_token"
    );
    assert_eq!(
        out(r#"{"claudeAiOauth": {"accessToken": "a", "expiresAt": 0}}"#),
        "no_refresh_token"
    );
    // A torn read must not condemn the slot.
    assert_eq!(out(r#"{"claudeAiOa"#), "transient");
    assert_eq!(out("not json"), "transient");
    assert_eq!(out(r#""just-a-string""#), "transient");
    assert!(server.requests().is_empty());
}

#[test]
fn a_request_that_never_left_is_not_logged() {
    let t = setup();
    testlog::capture();
    for origin in [
        unused_port_origin(),
        "https://platform.example.invalid".to_owned(),
    ] {
        let c = OAuthClient::with_origin(&t.env, &origin, None);
        let out = c.try_refresh_oauth_credentials(&refresh_credentials(), REFRESH_TIMEOUT);
        assert_eq!(out.error.as_deref(), Some("transient"));
    }
    assert!(at_least(Level::Info).is_empty(), "{:?}", testlog::records());
}

#[test]
fn no_reply_is_logged_with_the_generation() {
    let t = setup();
    let creds = refresh_credentials();
    let server = FakeServer::start(|_| Reply::Stall(Duration::from_secs(2)));
    testlog::capture();
    let out = t
        .client(&server)
        .try_refresh_oauth_credentials(&creds, REFRESH_TIMEOUT);
    assert_eq!(out.error.as_deref(), Some("transient"));
    let [warning] = warnings().try_into().unwrap();
    // "sha256:" and 12 hex digits, as the store's struckFingerprint begins.
    assert!(warning.contains(&credential_fingerprint(&creds).unwrap()[..19]));
    assert!(warning.contains("TimeoutError"));
}

#[test]
fn a_server_error_reply_is_logged_as_no_reply() {
    let t = setup();
    for code in [502, 503, 504] {
        testlog::capture();
        let (out, _) = refresh_with(&t, http_error(code, b"upstream error"));
        assert_eq!(out.error.as_deref(), Some("transient"));
        let [warning] = warnings().try_into().unwrap();
        assert!(warning.contains(&format!("HTTP {code}")));
    }
}

#[test]
fn an_unreadable_reply_keeps_its_bytes_out_of_the_log() {
    let t = setup();
    testlog::capture();
    let (out, _) = refresh_with(&t, Reply::raw(200, b"\xff{\"refresh_token\": \"leak-me\"}"));
    assert_eq!(out.error.as_deref(), Some("transient"));
    let [warning] = warnings().try_into().unwrap();
    assert!(warning.contains("UnicodeDecodeError"));
    assert!(!testlog::records().is_empty());
    assert!(!testlog::text().contains("leak-me"));
}

#[test]
fn an_error_reply_that_stops_mid_read_is_transient() {
    let t = setup();
    for (code, warned) in [(502, true), (400, false)] {
        testlog::capture();
        let reply = Reply::Truncated {
            status: code,
            announced: 100,
            body: b"par".to_vec(),
        };
        let (out, _) = refresh_with(&t, reply);
        assert_eq!(
            (out.error.as_deref(), out.credentials),
            (Some("transient"), None)
        );
        assert_eq!(!warnings().is_empty(), warned);
        assert!(testlog::text().contains("IncompleteRead"));
    }
}

#[test]
fn reply_text_stays_out_of_the_log_at_every_level() {
    let t = setup();
    testlog::capture();
    for reply in [
        http_error(
            400,
            br#"{"error": "invalid_request", "error_description": "MARKER"}"#,
        ),
        http_error(400, br#"{"error": "MARKER"}"#),
        http_error(400, br#"{"error": {"nested": "MARKER"}}"#),
        http_error(503, b"<html>MARKER</html>"),
    ] {
        let (out, _) = refresh_with(&t, reply);
        assert_eq!(out.error.as_deref(), Some("transient"));
    }
    let text = testlog::text();
    assert!(!text.contains("MARKER"));
    assert!(text.contains("HTTP 400, error invalid_request"));
    assert!(text.contains("HTTP 400, error unrecognised"));
}

#[test]
fn an_answered_refresh_is_not_logged_as_no_reply() {
    let t = setup();
    testlog::capture();
    for reply in [
        http_error(400, br#"{"error": "invalid_grant"}"#),
        http_error(400, br#"{"error": "temporarily_unavailable"}"#),
        http_error(429, b"slow down"),
    ] {
        refresh_with(&t, reply);
    }
    assert!(warnings().is_empty());
}

#[test]
fn the_token_account_is_kept_when_present() {
    let t = setup();
    let base =
        json!({"access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 3600});
    let with = |extra: Value| {
        let mut body = base.clone();
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        refresh_with(&t, Reply::json(200, &body)).0
    };
    let out = with(
        json!({"account": {"uuid": "acc-uuid", "email_address": "a@b.c"}, "organization": {"uuid": "org-uuid"}}),
    );
    assert_eq!(out.error, None);
    assert_eq!(
        out.token_account,
        Some(Identity {
            uuid: "acc-uuid".into(),
            email: Some("a@b.c".into()),
            organization_uuid: Some("org-uuid".into())
        })
    );
    assert_eq!(with(json!({})).token_account, None);
    assert_eq!(
        with(json!({"account": {"email_address": "a@b.c"}})).token_account,
        None
    );
    assert_eq!(
        with(json!({"account": {"uuid": 12345, "email_address": "a@b.c"}})).token_account,
        None
    );
    assert_eq!(
        with(json!({"account": {"uuid": "  acc-uuid  "}}))
            .token_account
            .unwrap()
            .uuid,
        "acc-uuid"
    );
    let out = with(
        json!({"account": {"uuid": "acc-uuid", "email_address": {"weird": 1}}, "organization": {"uuid": 99}}),
    );
    assert_eq!(out.error, None);
    assert_eq!(
        out.token_account,
        Some(Identity {
            uuid: "acc-uuid".into(),
            email: None,
            organization_uuid: None
        })
    );
}

// ---------------------------------------------------------------------------
// The profile lookup.

fn profile(t: &T, reply: Reply) -> Option<Identity> {
    let server = FakeServer::start(move |_| reply.clone());
    t.client(&server).fetch_oauth_profile("sk-live")
}

#[test]
fn the_profile_resolves_an_identity() {
    let t = setup();
    let server = FakeServer::start(|_| {
        Reply::json(
            200,
            &json!({"account": {"uuid": "acc-uuid", "email": "a@b.c"}, "organization": {"uuid": "org-uuid"}}),
        )
    });
    assert_eq!(
        t.client(&server).fetch_oauth_profile("sk-live"),
        Some(Identity {
            uuid: "acc-uuid".into(),
            email: Some("a@b.c".into()),
            organization_uuid: Some("org-uuid".into())
        })
    );
    let [req] = server.requests().try_into().unwrap();
    assert_eq!(req.path, "/api/oauth/profile");
    assert_eq!(req.header("authorization"), Some("Bearer sk-live"));
    // One bounded call: the lookup may only add latency, never hang a switch.
    assert_eq!(PROFILE_TIMEOUT, Duration::from_secs(5));
}

#[test]
fn the_profile_boundary_is_strict() {
    let t = setup();
    let none = OAuthClient::with_origin(&t.env, &unused_port_origin(), None)
        .fetch_oauth_profile("sk-live");
    assert_eq!(none, None);
    for body in [
        json!({"unexpected": true}),
        json!({"account": {"email": "a@b.c"}, "organization": {"uuid": "org-uuid"}}),
        json!({"account": {"uuid": 12345, "email": "a@b.c"}}),
        json!({"account": {"uuid": "   ", "email": "a@b.c"}}),
    ] {
        assert_eq!(profile(&t, Reply::json(200, &body)), None, "{body}");
    }
    assert_eq!(
        profile(&t, Reply::raw(200, b"<!doctype html><html>gateway error")),
        None
    );
    assert_eq!(
        profile(
            &t,
            Reply::json(200, &json!({"account": {"uuid": "  acc-uuid  "}}))
        )
        .unwrap()
        .uuid,
        "acc-uuid"
    );
    assert_eq!(
        profile(
            &t,
            Reply::json(200, &json!({"account": {"uuid": "acc-uuid"}}))
        ),
        Some(Identity {
            uuid: "acc-uuid".into(),
            email: None,
            organization_uuid: None
        })
    );
    assert_eq!(
        profile(
            &t,
            Reply::json(
                200,
                &json!({"account": {"uuid": "acc-uuid", "email": {"weird": true}}, "organization": {"uuid": 99}})
            )
        ),
        Some(Identity {
            uuid: "acc-uuid".into(),
            email: None,
            organization_uuid: None
        })
    );
}

#[test]
fn a_profile_401_is_unresolvable_with_a_log_warning() {
    let t = setup();
    testlog::capture();
    assert_eq!(profile(&t, Reply::raw(401, b"")), None);
    assert!(
        warnings()
            .iter()
            .any(|w| w.contains("401") && w.contains("pre-fix"))
    );
}

// ---------------------------------------------------------------------------
// Usage for an account: refresh and retry.

fn valid_credentials(access: &str, refresh: &str) -> String {
    json!({"claudeAiOauth": {
        "accessToken": access, "refreshToken": refresh,
        "expiresAt": (NOW as i64 + 3600) * 1000,
        "scopes": ["user:profile", "user:inference", "user:sessions:claude_code"],
        "subscriptionType": "pro", "rateLimitTier": "default_claude_ai",
    }, "organizationUuid": "org-1"})
    .to_string()
}

fn expired_credentials(refresh: &str) -> String {
    json!({"claudeAiOauth": {
        "accessToken": "old-access", "refreshToken": refresh,
        "expiresAt": (NOW as i64 - 1) * 1000,
        "scopes": ["user:profile", "user:inference", "user:sessions:claude_code"],
    }, "organizationUuid": "org-1"})
    .to_string()
}

fn usage_reply(h5: f64, d7: f64) -> Reply {
    usage_body(
        json!({"five_hour": {"utilization": h5, "resets_at": null}, "seven_day": {"utilization": d7, "resets_at": null}}),
    )
}

fn token_reply_with_scope() -> Reply {
    Reply::json(
        200,
        &json!({
            "access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 3600,
            "scope": "user:profile user:inference user:sessions:claude_code",
        }),
    )
}

type Persisted = RefCell<Vec<(String, String, String)>>;

fn recorder(store: &Persisted) -> impl Fn(&str, &str, &str) -> crate::Result<()> + '_ {
    move |n, e, c| {
        store.borrow_mut().push((n.into(), e.into(), c.into()));
        Ok(())
    }
}

#[test]
fn an_expired_token_is_refreshed_before_the_usage_fetch() {
    let t = setup();
    let server = FakeServer::start(|r: &Recorded| match r.path.as_str() {
        "/v1/oauth/token" => token_reply_with_scope(),
        "/api/oauth/usage" => {
            assert_eq!(r.header("authorization"), Some("Bearer new-access"));
            usage_reply(12.0, 34.0)
        }
        p => panic!("unexpected {p}"),
    });
    let store = Persisted::default();
    let persist = recorder(&store);
    let usage = t
        .client(&server)
        .fetch_usage_for_account(
            "1",
            "test@example.com",
            &expired_credentials("old-refresh"),
            false,
            Some(&persist),
        )
        .unwrap();
    assert_eq!(usage["five_hour"]["pct"], 12.0);
    let [(n, _, creds)] = store.take().try_into().unwrap();
    assert_eq!(n, "1");
    let merged: Value = serde_json::from_str(&creds).unwrap();
    assert_eq!(merged["organizationUuid"], "org-1");
    assert_eq!(merged["claudeAiOauth"]["accessToken"], "new-access");
    assert_eq!(merged["claudeAiOauth"]["refreshToken"], "new-refresh");
}

#[test]
fn a_401_is_retried_once_after_a_refresh() {
    let t = setup();
    let usage_calls = Arc::new(AtomicUsize::new(0));
    let calls = usage_calls.clone();
    let server = FakeServer::start(move |r: &Recorded| match r.path.as_str() {
        "/v1/oauth/token" => token_reply_with_scope(),
        "/api/oauth/usage" => {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                assert_eq!(r.header("authorization"), Some("Bearer old-access"));
                Reply::raw(401, b"")
            } else {
                assert_eq!(r.header("authorization"), Some("Bearer new-access"));
                usage_reply(56.0, 78.0)
            }
        }
        p => panic!("unexpected {p}"),
    });
    let store = Persisted::default();
    let persist = recorder(&store);
    let usage = t
        .client(&server)
        .fetch_usage_for_account(
            "2",
            "test@example.com",
            &valid_credentials("old-access", "old-refresh"),
            false,
            Some(&persist),
        )
        .unwrap();
    assert_eq!(usage["seven_day"]["pct"], 78.0);
    assert_eq!(usage_calls.load(Ordering::SeqCst), 2);
    let [(_, _, creds)] = store.take().try_into().unwrap();
    assert!(creds.contains("new-access"));
}

#[test]
fn a_valid_token_fetches_without_a_refresh() {
    let t = setup();
    let server = FakeServer::start(|r: &Recorded| {
        assert_eq!(r.path, "/api/oauth/usage");
        assert_eq!(r.header("authorization"), Some("Bearer old-access"));
        usage_reply(10.0, 20.0)
    });
    let usage = t
        .client(&server)
        .fetch_usage_for_account(
            "1",
            "test@example.com",
            &valid_credentials("old-access", "old-refresh"),
            false,
            None,
        )
        .unwrap();
    assert_eq!(usage["five_hour"]["pct"], 10.0);
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_failed_refresh_gives_no_usage() {
    let t = setup();
    let server = FakeServer::start(|r: &Recorded| match r.path.as_str() {
        "/v1/oauth/token" => Reply::raw(400, b""),
        _ => Reply::raw(401, b""),
    });
    let c = t.client(&server);
    assert_eq!(
        c.fetch_usage_for_account("1", "e", &expired_credentials("old-refresh"), false, None),
        None
    );
}

#[test]
fn a_refresh_works_without_stored_scopes() {
    let t = setup();
    let mut creds: Value = serde_json::from_str(&expired_credentials("old-refresh")).unwrap();
    creds["claudeAiOauth"]
        .as_object_mut()
        .unwrap()
        .remove("scopes");
    let server = FakeServer::start(|r: &Recorded| match r.path.as_str() {
        "/v1/oauth/token" => {
            assert!(r.json().get("scope").is_none());
            token_reply_with_scope()
        }
        _ => usage_reply(12.0, 34.0),
    });
    let store = Persisted::default();
    let persist = recorder(&store);
    let usage = t.client(&server).fetch_usage_for_account(
        "1",
        "e",
        &creds.to_string(),
        false,
        Some(&persist),
    );
    assert!(usage.is_some());
    assert_eq!(store.borrow().len(), 1);
}

#[test]
fn the_active_account_is_never_refreshed() {
    let t = setup();
    for creds in [
        expired_credentials("old-refresh"),
        valid_credentials("old-access", "old-refresh"),
    ] {
        let server = FakeServer::start(|r: &Recorded| match r.path.as_str() {
            "/v1/oauth/token" => panic!("the active account must not trigger a refresh POST"),
            _ => Reply::raw(401, b""),
        });
        let store = Persisted::default();
        let persist = recorder(&store);
        let usage =
            t.client(&server)
                .fetch_usage_for_account("1", "e", &creds, true, Some(&persist));
        assert_eq!(usage, None);
        assert!(store.borrow().is_empty());
        assert_eq!(server.paths(), vec!["/api/oauth/usage"]);
    }
}

#[test]
fn a_persist_failure_logs_a_warning_with_the_recovery_hint() {
    let _t = setup();
    testlog::capture();
    let boom = |_: &str, _: &str, _: &str| -> crate::Result<()> {
        Err(crate::Error::Lock("disk exploded".into()))
    };
    persist(
        &crate::printer::Printer::default(),
        Some(&boom),
        "1",
        "test@example.com",
        "{}",
    );
    let [msg] = warnings().try_into().unwrap();
    assert!(msg.contains("failed to persist"));
    assert!(msg.contains("cswap --add-account"));
    assert!(msg.contains("test@example.com"));
}

#[test]
fn usage_outcomes_carry_their_kind() {
    let t = setup();
    let creds = valid_credentials("old-access", "old-refresh");
    let fetch = |reply: Reply| {
        let server = FakeServer::start(move |_| reply.clone());
        t.client(&server).try_fetch_usage_for_account(
            "1",
            "a@b.c",
            &creds,
            false,
            FetchOptions::default(),
        )
    };
    let ok = fetch(usage_body(
        json!({"five_hour": {"utilization": 12.0, "resets_at": null}}),
    ));
    assert_eq!(ok.error, None);
    assert_eq!(ok.usage.unwrap()["five_hour"]["pct"], 12.0);

    for (retry, shown) in [("42", "retry-after 42s"), ("0", "retry-after 0s")] {
        testlog::capture();
        let out = fetch(hdrs(429, &[("Retry-After", retry)]));
        assert_eq!(out.usage, None);
        assert_eq!(out.error.as_deref(), Some("http-429"));
        assert_eq!(out.retry_after_s, Some(retry.parse().unwrap()));
        let line = warnings()
            .into_iter()
            .find(|m| m.contains("http-429"))
            .unwrap();
        // The line users paste into public issues: account number and the
        // server's Retry-After, never the email.
        assert!(line.contains("account 1"));
        assert!(line.contains(shown));
        assert!(!line.contains("a@b.c"));
        assert!(line.contains("usage-endpoint budget"));
    }

    assert_eq!(
        fetch(Reply::Stall(Duration::from_secs(2))).error.as_deref(),
        Some("timeout")
    );
    let c = t.client(&FakeServer::start(|_| panic!("no request")));
    let out = c.try_fetch_usage_for_account(
        "1",
        "a@b.c",
        r#"{"claudeAiOauth": {}}"#,
        false,
        FetchOptions::default(),
    );
    assert_eq!(out.error.as_deref(), Some("no-access-token"));
}

#[test]
fn a_dead_lineage_is_reported_as_invalid_grant() {
    let t = setup();
    // Expired token and dead refresh: no usage request on a lost cause.
    let server = FakeServer::start(|r: &Recorded| match r.path.as_str() {
        "/v1/oauth/token" => http_error(400, br#"{"error": "invalid_grant"}"#),
        p => panic!("unexpected {p}"),
    });
    let creds = expired_credentials("dead-refresh");
    let out = t.client(&server).try_fetch_usage_for_account(
        "1",
        "a@b.c",
        &creds,
        false,
        FetchOptions::default(),
    );
    assert_eq!(out.error.as_deref(), Some("invalid_grant"));
    assert_eq!(out.struck_fp, credential_fingerprint(&creds));

    // A valid-looking token, a 401, and a dead refresh.
    let server = FakeServer::start(|r: &Recorded| match r.path.as_str() {
        "/v1/oauth/token" => http_error(400, br#"{"error": "invalid_grant"}"#),
        _ => Reply::raw(401, b""),
    });
    let creds = valid_credentials("good-access", "dead-refresh");
    let out = t.client(&server).try_fetch_usage_for_account(
        "1",
        "a@b.c",
        &creds,
        false,
        FetchOptions::default(),
    );
    assert_eq!(out.error.as_deref(), Some("invalid_grant"));

    // A transient refresh failure stays refresh-failed.
    let server = FakeServer::start(|r: &Recorded| match r.path.as_str() {
        "/v1/oauth/token" => http_error(503, b""),
        _ => Reply::raw(401, b""),
    });
    let out = t.client(&server).try_fetch_usage_for_account(
        "1",
        "a@b.c",
        &creds,
        false,
        FetchOptions::default(),
    );
    assert_eq!(out.error.as_deref(), Some("refresh-failed"));
    assert_eq!(out.struck_fp, None);
}

#[test]
fn the_strike_follows_the_bytes_the_gate_consumed() {
    let t = setup();
    let server = FakeServer::start(|_| panic!("no request"));
    let via = |_: &str, _: &str, _: &str| RefreshOutcome {
        consumed_fp: Some("sha256:gate".into()),
        ..RefreshOutcome::failed("invalid_grant")
    };
    let out = t.client(&server).try_fetch_usage_for_account(
        "1",
        "a@b.c",
        &expired_credentials("r"),
        false,
        FetchOptions {
            refresh_via: Some(&via),
            ..Default::default()
        },
    );
    assert_eq!(out.error.as_deref(), Some("invalid_grant"));
    assert_eq!(out.struck_fp.as_deref(), Some("sha256:gate"));
}

#[test]
fn a_deterministic_refusal_does_not_spend_a_doomed_request() {
    let t = setup();
    let creds =
        json!({"claudeAiOauth": {"accessToken": "expired", "refreshToken": "r", "expiresAt": 1}})
            .to_string();
    for kind in ["consume-busy", "live-login"] {
        let server = FakeServer::start(|_| panic!("no request"));
        let via = move |_: &str, _: &str, _: &str| RefreshOutcome::failed(kind);
        let out = t.client(&server).try_fetch_usage_for_account(
            "1",
            "a@example.com",
            &creds,
            false,
            FetchOptions {
                refresh_via: Some(&via),
                ..Default::default()
            },
        );
        assert_eq!(out.error.as_deref(), Some(kind));
        assert_eq!(out.struck_fp, None);
        assert!(server.requests().is_empty());
    }
}

// ---------------------------------------------------------------------------
// Rate-limit headers and the header probe.

const UNIFIED: &[(&str, &str)] = &[
    ("anthropic-ratelimit-unified-status", "allowed"),
    ("anthropic-ratelimit-unified-5h-status", "allowed"),
    ("anthropic-ratelimit-unified-5h-utilization", "0.34"),
    ("anthropic-ratelimit-unified-5h-reset", "1790766000"),
    ("anthropic-ratelimit-unified-7d-status", "allowed"),
    ("anthropic-ratelimit-unified-7d-utilization", "0.6"),
    ("anthropic-ratelimit-unified-7d-reset", "1791154800"),
    (
        "anthropic-ratelimit-unified-representative-claim",
        "five_hour",
    ),
];

fn unified() -> Vec<(String, String)> {
    UNIFIED
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

/// `pairs` with `key` set to `value` (removed when `None`).
fn set(mut pairs: Vec<(String, String)>, key: &str, value: Option<&str>) -> Vec<(String, String)> {
    pairs.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
    if let Some(v) = value {
        pairs.push((key.into(), v.into()));
    }
    pairs
}

fn u(suffix: &str) -> String {
    format!("anthropic-ratelimit-unified-{suffix}")
}

fn parse(pairs: &[(String, String)]) -> Map<String, Value> {
    parse_unified_ratelimit_headers(&Headers(pairs.to_vec()))
}

#[test]
fn headers_map_to_the_usage_api_shape() {
    let data = parse(&unified());
    assert_eq!(data["five_hour"]["utilization"], 34.0);
    assert_eq!(data["seven_day"]["utilization"], 60.0);
    assert_eq!(
        ts(data["five_hour"]["resets_at"].as_str().unwrap()),
        1790766000.0
    );
    let usage = built(Value::Object(data)).unwrap();
    assert_eq!(usage["five_hour"]["pct"], 34.0);
    assert_eq!(usage["seven_day"]["pct"], 60.0);
    assert!(usage["seven_day"].get("clock").is_some());
    assert!(usage.get("scoped").is_none());

    let no_7d: Vec<_> = unified()
        .into_iter()
        .filter(|(k, _)| !k.contains("-7d-"))
        .collect();
    assert_eq!(parse(&no_7d).keys().collect::<Vec<_>>(), vec!["five_hour"]);
    let bad_reset = set(unified(), &u("5h-reset"), Some("soon"));
    assert_eq!(parse(&bad_reset)["five_hour"], json!({"utilization": 34.0}));
    assert!(parse(&[]).is_empty());

    let fable = set(
        set(unified(), &u("7d_oi-utilization"), Some("0.82")),
        &u("7d_oi-reset"),
        Some("1791154800"),
    );
    let usage = built(Value::Object(parse(&fable))).unwrap();
    let [row] = usage["scoped"]
        .as_array()
        .unwrap()
        .clone()
        .try_into()
        .unwrap();
    assert_eq!(
        (row["name"].as_str(), row["pct"].as_f64()),
        (Some("Fable"), Some(82.0))
    );
    assert_eq!(ts(row["resets_at"].as_str().unwrap()), 1791154800.0);

    let rejected = set(
        set(unified(), &u("status"), Some("rejected")),
        &u("reset"),
        Some("1790766000"),
    );
    assert_eq!(
        ts(parse(&rejected)["rejected"]["resets_at"].as_str().unwrap()),
        1790766000.0
    );
}

fn probe_outcome(t: &T, data: Map<String, Value>) -> UsageOutcome {
    OAuthClient::new(&t.env).usage_from_probe_data(data, "for account 2")
}

#[test]
fn an_unusable_header_utilization_fails_the_reading() {
    let t = setup();
    let base = vec![
        (u("5h-utilization"), "0.2".to_owned()),
        (u("7d-utilization"), "0.4".to_owned()),
    ];
    for window in ["5h", "7d"] {
        for bad in ["nan", "inf", "-0.1", "", "high", "1e308"] {
            let pairs = set(
                base.clone(),
                &u(&format!("{window}-utilization")),
                Some(bad),
            );
            let out = probe_outcome(&t, parse(&pairs));
            assert_eq!(
                (out.usage, out.error.as_deref()),
                (None, Some("bad-response")),
                "{window} {bad}"
            );
        }
    }
    // A 5h window that is present but has no figure is not "no 5h window".
    for (suffix, value) in [
        ("reset", "1791154800"),
        ("status", "allowed"),
        ("status", "rejected"),
    ] {
        let pairs = vec![
            (u("7d-utilization"), "0.4".into()),
            (u(&format!("5h-{suffix}")), value.into()),
        ];
        assert_eq!(
            probe_outcome(&t, parse(&pairs)).error.as_deref(),
            Some("bad-response")
        );
    }
}

#[test]
fn a_probe_without_a_5h_header_reads_as_weekly_only() {
    let t = setup();
    let pairs = vec![
        (u("status"), "allowed".to_owned()),
        (u("7d-utilization"), "0.88".into()),
        (u("7d-reset"), "1791154800".into()),
        (u("representative-claim"), "seven_day".into()),
    ];
    let out = probe_outcome(&t, parse(&pairs));
    assert_eq!(out.error, None);
    let usage = out.usage.unwrap();
    assert!(usage.get("five_hour").is_none());
    assert_eq!(account_headroom(Some(&usage), NO_MODELS), Some(12.0));

    // A Fable bucket header is not a 7d window header.
    let pairs = vec![
        (u("5h-utilization"), "0.2".to_owned()),
        (u("7d_oi-reset"), "1791154800".into()),
    ];
    let out = probe_outcome(&t, parse(&pairs));
    assert_eq!(out.error, None);
    assert!(out.usage.unwrap().get("seven_day").is_none());
}

const SETUP_TOKEN: &str = "sk-ant-oat01-secret-token";
const FABLE: &str = "claude-fable-5-1";
const FABLE_CLAIM: &str = "seven_day_overage_included";

fn setup_creds() -> String {
    json!({"claudeAiOauth": {"accessToken": SETUP_TOKEN, "scopes": ["user:inference"]}}).to_string()
}

/// A server answering the usage endpoint with a 429 and each probe by its
/// model.
fn probe_server(main: Reply, fable: Option<Reply>) -> FakeServer {
    FakeServer::start(move |r: &Recorded| {
        if r.path == "/api/oauth/usage" {
            return hdrs(429, &[("Retry-After", "318")]);
        }
        assert_eq!(r.path, "/v1/messages");
        match r.json()["model"].as_str().unwrap() {
            USAGE_PROBE_MODEL => main.clone(),
            FABLE => fable.clone().expect("no Fable probe expected"),
            m => panic!("unexpected model {m}"),
        }
    })
}

fn models_asked(server: &FakeServer) -> Vec<String> {
    server
        .requests()
        .iter()
        .filter(|r| r.path == "/v1/messages")
        .map(|r| r.json()["model"].as_str().unwrap().to_owned())
        .collect()
}

struct Probe<'a> {
    creds: String,
    header_probe: bool,
    scoped_probe: bool,
    last_usage: Option<&'a Value>,
    is_active: bool,
}

impl Default for Probe<'_> {
    fn default() -> Self {
        Probe {
            creds: setup_creds(),
            header_probe: true,
            scoped_probe: false,
            last_usage: None,
            is_active: false,
        }
    }
}

fn probe_fetch(t: &T, server: &FakeServer, p: Probe<'_>) -> UsageOutcome {
    t.client(server).try_fetch_usage_for_account(
        "3",
        "a@b.c",
        &p.creds,
        p.is_active,
        FetchOptions {
            header_probe: p.header_probe,
            scoped_probe: p.scoped_probe,
            last_usage: p.last_usage,
            ..Default::default()
        },
    )
}

#[test]
fn a_setup_token_skips_the_endpoint_and_probes() {
    let t = setup();
    let server = probe_server(hdrs_owned(200, &unified()), None);
    testlog::capture();
    let out = probe_fetch(&t, &server, Probe::default());
    assert_eq!((out.error.as_deref(), out.retry_after_s), (None, None));
    let usage = out.usage.unwrap();
    assert_eq!(usage["five_hour"]["pct"], 34.0);
    assert_eq!(usage["seven_day"]["pct"], 60.0);
    assert_eq!(usage["source"], USAGE_SOURCE_HEADERS);
    assert!(usage.get("rejected").is_none() && usage.get("scoped").is_none());
    // Never the usage endpoint; one request, the Fable probe being an opt-in.
    let [req] = server.requests().try_into().unwrap();
    assert_eq!(
        (req.method.as_str(), req.path.as_str()),
        ("POST", "/v1/messages")
    );
    assert_eq!(
        req.header("authorization"),
        Some(format!("Bearer {SETUP_TOKEN}").as_str())
    );
    assert_eq!(req.header("anthropic-beta"), Some(OAUTH_BETA_HEADER));
    assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
    let body = req.json();
    assert_eq!(body["model"], USAGE_PROBE_MODEL);
    assert_eq!(body["max_tokens"], 1);
    assert_eq!(body["system"], USAGE_PROBE_SYSTEM);
    assert!(at_least(Level::Warn).is_empty());
    assert!(!testlog::text().contains(SETUP_TOKEN));
}

fn fable_headers(
    t: &T,
    reset_in_s: f64,
    overrides: &[(&str, Option<&str>)],
) -> Vec<(String, String)> {
    let reset = format!("{}", (epoch_secs(t.now()) + reset_in_s) as i64);
    let mut v = unified();
    v = set(v, &u("7d_oi-status"), Some("allowed_warning"));
    v = set(v, &u("7d_oi-utilization"), Some("0.97"));
    v = set(v, &u("7d_oi-reset"), Some(&reset));
    for (suffix, value) in overrides {
        v = set(v, &u(suffix), *value);
    }
    v
}

fn get<'a>(pairs: &'a [(String, String)], key: &str) -> &'a str {
    &pairs.iter().find(|(k, _)| k == key).unwrap().1
}

fn refused(pairs: Vec<(String, String)>, claim: Option<&str>) -> Reply {
    let pairs = set(
        set(pairs, &u("status"), Some("rejected")),
        &u("representative-claim"),
        claim,
    );
    hdrs_owned(429, &pairs)
}

fn fable_fetch(
    t: &T,
    fable: Reply,
    main: Option<Reply>,
    last: Option<&Value>,
) -> (UsageOutcome, Vec<String>) {
    let server = probe_server(
        main.unwrap_or_else(|| hdrs_owned(200, &unified())),
        Some(fable),
    );
    let out = probe_fetch(
        t,
        &server,
        Probe {
            scoped_probe: true,
            last_usage: last,
            ..Default::default()
        },
    );
    (out, models_asked(&server))
}

fn only_row(usage: &Value) -> Value {
    let rows = usage["scoped"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{usage}");
    rows[0].clone()
}

#[test]
fn the_fable_bucket_is_read_from_a_fable_probe() {
    let t = setup();
    let (out, asked) = fable_fetch(
        &t,
        hdrs_owned(200, &fable_headers(&t, 3.0 * 86400.0, &[])),
        None,
        None,
    );
    assert_eq!(asked, vec![USAGE_PROBE_MODEL, FABLE]);
    let usage = out.usage.unwrap();
    assert_eq!(usage["seven_day"]["pct"], 60.0);
    let row = only_row(&usage);
    assert_eq!(
        (row["name"].as_str(), row["pct"].as_f64()),
        (Some("Fable"), Some(97.0))
    );
    assert!(row["resets_at"].is_string());
    // A bucket with room is asked about again on the next poll.
    assert!(row.get("probe_after").is_none());
}

#[test]
fn a_refused_fable_reads_at_its_limit_whatever_its_pct() {
    let t = setup();
    let mut values = fable_headers(&t, 3.0 * 86400.0, &[("7d_oi-status", Some("rejected"))]);
    values.push(("Retry-After".into(), "600".into()));
    let (out, _) = fable_fetch(&t, refused(values.clone(), Some(FABLE_CLAIM)), None, None);
    let usage = out.usage.unwrap();
    assert_eq!(usage["five_hour"]["pct"], 34.0);
    assert_eq!(usage["seven_day"]["pct"], 60.0);
    assert!(usage.get("rejected").is_none());
    let row = only_row(&usage);
    assert_eq!(row["pct"], 100.0);
    assert_eq!(
        ts(row["resets_at"].as_str().unwrap()),
        get(&values, &u("7d_oi-reset")).parse::<f64>().unwrap()
    );
    assert_eq!(ts(row["probe_after"].as_str().unwrap()), NOW + 600.0);
    assert_eq!(account_headroom(Some(&usage), NO_MODELS), Some(40.0));
    assert_eq!(account_headroom(Some(&usage), &["Fable"]), Some(0.0));
}

#[test]
fn a_refused_fable_names_its_reset_from_what_it_has() {
    let t = setup();
    // No utilization header: the row stays at 100%, resetting at the bucket's
    // own reset, which is also when it is asked about again.
    let reset = NOW + 2.0 * 86400.0;
    let pairs = vec![
        (u("7d_oi-reset"), format!("{}", reset as i64)),
        (u("reset"), format!("{}", (reset - 3600.0) as i64)),
    ];
    let (out, _) = fable_fetch(&t, refused(pairs, Some(FABLE_CLAIM)), None, None);
    let row = only_row(&out.usage.unwrap());
    assert_eq!(row["pct"], 100.0);
    assert_eq!(ts(row["resets_at"].as_str().unwrap()), reset);
    assert_eq!(ts(row["probe_after"].as_str().unwrap()), reset);

    // The unified reset, under Fable's claim or none.
    for claim in [Some(FABLE_CLAIM), None] {
        let reset = NOW + 86400.0;
        let (out, _) = fable_fetch(
            &t,
            refused(vec![(u("reset"), format!("{}", reset as i64))], claim),
            None,
            None,
        );
        let row = only_row(&out.usage.unwrap());
        assert_eq!(row["pct"], 100.0);
        assert_eq!(ts(row["resets_at"].as_str().unwrap()), reset);
        assert_eq!(ts(row["probe_after"].as_str().unwrap()), reset);
    }

    // Neither a reset nor a Retry-After: asked again after the fallback.
    let (out, _) = fable_fetch(&t, refused(vec![], Some(FABLE_CLAIM)), None, None);
    let row = only_row(&out.usage.unwrap());
    assert_eq!(row["pct"], 100.0);
    assert!(row.get("resets_at").is_none());
    assert_eq!(
        ts(row["probe_after"].as_str().unwrap()),
        NOW + poll_policy::SCOPED_PROBE_RETRY_S
    );
}

#[test]
fn a_served_fable_response_can_say_the_bucket_is_spent() {
    let t = setup();
    for (overrides, pct) in [
        // Served past the limit: Claude Code 2.1.322 reads this pair as the
        // request running on usage credits.
        (
            vec![
                ("status", Some("rejected")),
                ("overage-status", Some("allowed")),
                ("representative-claim", Some(FABLE_CLAIM)),
            ],
            100.0,
        ),
        (vec![("7d_oi-status", Some("rejected"))], 100.0),
        (vec![("7d_oi-utilization", Some("1.0"))], 100.0),
        (vec![("7d_oi-utilization", Some("1.2"))], 120.0),
    ] {
        let headers = fable_headers(&t, 3.0 * 86400.0, &overrides);
        let (out, _) = fable_fetch(&t, hdrs_owned(200, &headers), None, None);
        let usage = out.usage.unwrap();
        let row = only_row(&usage);
        assert_eq!(row["pct"], pct);
        let reset: f64 = get(&headers, &u("7d_oi-reset")).parse().unwrap();
        assert_eq!(ts(row["resets_at"].as_str().unwrap()), reset);
        assert_eq!(ts(row["probe_after"].as_str().unwrap()), reset);
        assert!(usage.get("rejected").is_none());
        assert_eq!(account_headroom(Some(&usage), NO_MODELS), Some(40.0));
    }
}

#[test]
fn a_rejection_naming_another_limit_is_not_fables() {
    let t = setup();
    for claim in [
        "five_hour",
        "seven_day",
        "overage",
        "seven_day_opus",
        "a_limit_added_later",
    ] {
        for served in [false, true] {
            let mut headers = fable_headers(
                &t,
                3.0 * 86400.0,
                &[
                    ("status", Some("rejected")),
                    ("representative-claim", Some(claim)),
                    ("7d_oi-utilization", Some("0.4")),
                    ("7d_oi-status", Some("allowed")),
                ],
            );
            headers.push(("Retry-After".into(), "600".into()));
            let reply = hdrs_owned(if served { 200 } else { 429 }, &headers);
            let (out, _) = fable_fetch(&t, reply, None, None);
            let usage = out.usage.unwrap();
            let row = only_row(&usage);
            assert_eq!(row["pct"], 40.0);
            assert!(row.get("probe_after").is_none());
            assert!(usage.get("rejected").is_none());
        }
    }
}

#[test]
fn another_limits_retry_after_is_not_fables_deadline() {
    let t = setup();
    let mut headers = fable_headers(
        &t,
        3.0 * 86400.0,
        &[
            ("status", Some("rejected")),
            ("7d_oi-status", Some("rejected")),
        ],
    );
    headers.push(("Retry-After".into(), "600".into()));
    let (out, _) = fable_fetch(&t, hdrs_owned(429, &headers), None, None);
    let row = only_row(&out.usage.unwrap());
    assert_eq!(row["pct"], 100.0);
    assert_eq!(
        row["probe_after"],
        row["resets_at"]
            .as_str()
            .map(|r| iso(ts(r)))
            .unwrap()
            .as_str()
    );
}

fn spent_reading(t: &T) -> Value {
    let values = fable_headers(t, 3.0 * 86400.0, &[("7d_oi-status", Some("rejected"))]);
    fable_fetch(t, refused(values, Some(FABLE_CLAIM)), None, None)
        .0
        .usage
        .unwrap()
}

#[test]
fn no_fable_request_while_the_stored_row_is_spent() {
    let t = setup();
    let stored = spent_reading(&t);
    let (out, asked) = fable_fetch(
        &t,
        hdrs_owned(200, &fable_headers(&t, 3.0 * 86400.0, &[])),
        None,
        Some(&stored),
    );
    assert_eq!(asked, vec![USAGE_PROBE_MODEL]);
    let usage = out.usage.unwrap();
    let (kept, row) = (only_row(&stored), only_row(&usage));
    for key in ["name", "pct", "resets_at", "probe_after"] {
        assert_eq!(row[key], kept[key], "{key}");
    }
    assert_eq!(usage["seven_day"]["pct"], 60.0);
    assert_eq!(account_headroom(Some(&usage), &["Fable"]), Some(0.0));
}

fn stored_row(t: &T, change: impl FnOnce(&mut Map<String, Value>)) -> Value {
    let mut row = only_row(&spent_reading(t));
    change(row.as_object_mut().unwrap());
    json!({"scoped": [row], "source": USAGE_SOURCE_HEADERS})
}

#[test]
fn fable_is_asked_again_once_the_pause_ends() {
    let t = setup();
    let stored = stored_row(&t, |r| {
        r.insert("probe_after".into(), iso(NOW - 1.0).into());
    });
    let fable = hdrs_owned(
        200,
        &fable_headers(&t, 3.0 * 86400.0, &[("7d_oi-utilization", Some("0.02"))]),
    );
    let (out, asked) = fable_fetch(&t, fable, None, Some(&stored));
    assert_eq!(asked, vec![USAGE_PROBE_MODEL, FABLE]);
    let row = only_row(&out.usage.unwrap());
    assert_eq!(row["pct"], 2.0);
    assert!(row.get("probe_after").is_none());
}

#[test]
fn a_stored_row_that_cannot_be_trusted_is_not_kept() {
    let t = setup();
    type Change = Box<dyn Fn(&mut Map<String, Value>)>;
    let changes: Vec<Change> = vec![
        Box::new(|r| {
            r.insert("resets_at".into(), iso(NOW - 1.0).into());
        }),
        Box::new(|r| {
            r.insert("probe_after".into(), iso(NOW + 30.0 * 86400.0).into());
        }),
        Box::new(|r| {
            r.insert("probe_after".into(), "soon".into());
        }),
        Box::new(|r| {
            r.insert("resets_at".into(), "2026-13-45".into());
        }),
        Box::new(|r| {
            r.insert("pct".into(), Value::Null);
        }),
    ];
    for change in changes {
        let stored = stored_row(&t, |r| change(r));
        let (out, asked) = fable_fetch(
            &t,
            hdrs_owned(200, &fable_headers(&t, 3.0 * 86400.0, &[])),
            None,
            Some(&stored),
        );
        assert_eq!(asked, vec![USAGE_PROBE_MODEL, FABLE]);
        assert_eq!(only_row(&out.usage.unwrap())["pct"], 97.0);
    }
}

#[test]
fn turning_the_fable_probe_off_drops_a_kept_row() {
    let t = setup();
    let stored = spent_reading(&t);
    let server = probe_server(hdrs_owned(200, &unified()), None);
    let out = probe_fetch(
        &t,
        &server,
        Probe {
            last_usage: Some(&stored),
            ..Default::default()
        },
    );
    assert_eq!(server.requests().len(), 1);
    assert!(out.usage.unwrap().get("scoped").is_none());
}

#[test]
fn a_failed_fable_probe_keeps_the_main_reading() {
    let t = setup();
    let mut bare = fable_headers(&t, 3.0 * 86400.0, &[]);
    bare.push(("Retry-After".into(), "30".into()));
    // A bare 429 proves nothing about Fable, even with a utilization header.
    for fable in [
        hdrs_owned(429, &bare),
        Reply::raw(404, b"nf"),
        Reply::Hangup,
    ] {
        let (out, _) = fable_fetch(&t, fable, None, None);
        assert_eq!(out.error, None);
        let usage = out.usage.unwrap();
        assert_eq!(usage["seven_day"]["pct"], 60.0);
        assert!(usage.get("scoped").is_none());
    }
}

fn refused_main() -> Reply {
    let pairs = set(unified(), &u("status"), Some("rejected"));
    hdrs_owned(429, &set(pairs, "Retry-After", Some("600")))
}

#[test]
fn no_fable_probe_after_a_refused_or_overage_main_probe() {
    let t = setup();
    let fable = || hdrs_owned(200, &fable_headers(&t, 3.0 * 86400.0, &[]));
    let (out, asked) = fable_fetch(&t, fable(), Some(refused_main()), None);
    let usage = out.usage.unwrap();
    assert_eq!(usage["rejected"]["retry_after_s"], 600.0);
    assert!(usage.get("scoped").is_none());
    assert_eq!(asked, vec![USAGE_PROBE_MODEL]);

    // A served response can say rejected too (the account is on credits).
    let served = set(
        set(unified(), &u("status"), Some("rejected")),
        &u("overage-status"),
        Some("allowed"),
    );
    let (out, asked) = fable_fetch(&t, fable(), Some(hdrs_owned(200, &served)), None);
    assert_eq!(asked, vec![USAGE_PROBE_MODEL]);
    let usage = out.usage.unwrap();
    assert!(usage.get("rejected").is_some() && usage.get("scoped").is_none());
}

#[test]
fn a_spent_fable_row_survives_a_refused_main_probe() {
    let t = setup();
    let mains = [
        set(unified(), "Retry-After", Some("600")),
        // The reading then drops the account's windows and keeps the refusal.
        vec![
            (u("5h-status"), "rejected".to_owned()),
            (u("7d-utilization"), "0.6".into()),
        ],
    ];
    for main in mains {
        let stored = spent_reading(&t);
        let main = hdrs_owned(429, &set(main, &u("status"), Some("rejected")));
        let fable = || hdrs_owned(200, &fable_headers(&t, 3.0 * 86400.0, &[]));
        let (out, asked) = fable_fetch(&t, fable(), Some(main), Some(&stored));
        assert_eq!(asked, vec![USAGE_PROBE_MODEL]);
        let usage = out.usage.unwrap();
        assert_eq!(
            only_row(&usage)["probe_after"],
            only_row(&stored)["probe_after"]
        );
        // The kept row does not make a refused account look usable.
        assert!(usage.get("rejected").is_some());
        assert_eq!(account_headroom(Some(&usage), NO_MODELS), Some(0.0));
        // The refusal has ended: Fable is still not asked.
        let (_, asked) = fable_fetch(&t, fable(), None, Some(&usage));
        assert_eq!(asked, vec![USAGE_PROBE_MODEL]);
    }
}

#[test]
fn the_probe_answers_for_active_accounts_and_only_when_enabled() {
    let t = setup();
    let server = probe_server(hdrs_owned(200, &unified()), None);
    let out = probe_fetch(
        &t,
        &server,
        Probe {
            is_active: true,
            ..Default::default()
        },
    );
    assert_eq!(out.usage.unwrap()["seven_day"]["pct"], 60.0);
    for is_active in [false, true] {
        let server = probe_server(hdrs_owned(200, &unified()), None);
        let out = probe_fetch(
            &t,
            &server,
            Probe {
                header_probe: false,
                is_active,
                ..Default::default()
            },
        );
        assert_eq!(
            (out.usage, out.error.as_deref()),
            (None, Some("setup-token"))
        );
        assert!(server.requests().is_empty());
    }
}

#[test]
fn an_exhausted_account_reads_headers_off_the_429() {
    let t = setup();
    let values = set(
        set(unified(), &u("status"), Some("rejected")),
        &u("5h-utilization"),
        Some("1.0"),
    );
    let server = probe_server(hdrs_owned(429, &values), None);
    let out = probe_fetch(&t, &server, Probe::default());
    assert_eq!(out.error, None);
    let usage = out.usage.unwrap();
    assert_eq!(usage["five_hour"]["pct"], 100.0);
    assert_eq!(account_headroom(Some(&usage), NO_MODELS), Some(0.0));
}

#[test]
fn a_rejected_probe_below_100_is_still_at_its_limit() {
    let t = setup();
    let server = probe_server(refused_main(), None);
    testlog::capture();
    let out = probe_fetch(&t, &server, Probe::default());
    let usage = out.usage.unwrap();
    assert_eq!(usage["five_hour"]["pct"], 34.0);
    assert_eq!(usage["seven_day"]["pct"], 60.0);
    assert_eq!(usage["rejected"]["retry_after_s"], 600.0);
    let until = usage["rejected"]["resets_at"].as_str().unwrap();
    assert_eq!(ts(until), NOW + 600.0);
    assert_eq!(account_headroom(Some(&usage), NO_MODELS), Some(0.0));
    assert!(
        relevant_windows(Some(&usage), NO_MODELS).contains(&Window::new(
            "rejected",
            100.0,
            Some(until)
        ))
    );
    let line = &at_least(Level::Warn)[0];
    assert!(
        line.contains("rejected") && line.contains("account 3"),
        "{line}"
    );
    assert!(line.contains("retry-after 600.0"), "{line}");
    assert!(!line.contains("a@b.c") && !line.contains(SETUP_TOKEN));
}

#[test]
fn a_rejected_probe_with_an_unreadable_window_keeps_its_refusal() {
    let t = setup();
    for five_hour in [
        vec![("5h-utilization", "1e308")],
        vec![("5h-utilization", "nan")],
        vec![("5h-utilization", "inf")],
        vec![("5h-utilization", "-0.1")],
        vec![("5h-utilization", "")],
        vec![("5h-utilization", "high")],
        vec![("5h-status", "rejected")],
    ] {
        let mut pairs: Vec<(String, String)> = five_hour
            .iter()
            .map(|(k, v)| (u(k), (*v).to_owned()))
            .collect();
        pairs.push((u("status"), "rejected".into()));
        pairs.push((u("7d-utilization"), "0.6".into()));
        pairs.push((u("reset"), format!("{}", (NOW + 1800.0) as i64)));
        pairs.push(("Retry-After".into(), "600".into()));
        let server = probe_server(hdrs_owned(429, &pairs), None);
        let out = probe_fetch(&t, &server, Probe::default());
        assert_eq!(out.error, None);
        let usage = out.usage.unwrap();
        assert_eq!(usage["rejected"]["retry_after_s"], 600.0);
        assert_eq!(usage["source"], USAGE_SOURCE_HEADERS);
        assert!(usage.get("five_hour").is_none() && usage.get("seven_day").is_none());
        let until = usage["rejected"]["resets_at"].as_str().unwrap();
        assert_eq!(
            relevant_windows(Some(&usage), NO_MODELS),
            vec![Window::new("rejected", 100.0, Some(until))]
        );
    }
}

#[test]
fn probe_failures_keep_their_kind() {
    let t = setup();
    for values in [
        vec![("Retry-After".to_owned(), "30".to_owned())],
        set(unified(), "Retry-After", Some("30")),
    ] {
        let server = probe_server(hdrs_owned(429, &values), None);
        let out = probe_fetch(&t, &server, Probe::default());
        // Only unified-status rejected proves the quota refuses.
        assert_eq!(
            (out.usage, out.error.as_deref(), out.retry_after_s),
            (None, Some("http-429"), Some(30.0))
        );
    }
    let server = probe_server(Reply::raw(401, b""), None);
    assert_eq!(
        probe_fetch(&t, &server, Probe::default()).error.as_deref(),
        Some("http-401")
    );
    let server = probe_server(Reply::raw(200, b"{}"), None);
    let out = probe_fetch(&t, &server, Probe::default());
    assert_eq!(
        (out.usage, out.error.as_deref()),
        (None, Some("bad-response"))
    );
    let server = probe_server(Reply::Stall(Duration::from_secs(2)), None);
    assert_eq!(
        probe_fetch(&t, &server, Probe::default()).error.as_deref(),
        Some("timeout")
    );
}

#[test]
fn login_credentials_never_probe() {
    let t = setup();
    let creds = json!({"claudeAiOauth": {
        "accessToken": "a", "refreshToken": "r", "expiresAt": (NOW as i64 + 3600) * 1000,
        "scopes": ["user:inference", "user:profile"],
    }})
    .to_string();
    let server = probe_server(hdrs_owned(200, &unified()), None);
    let out = probe_fetch(
        &t,
        &server,
        Probe {
            creds,
            ..Default::default()
        },
    );
    assert_eq!(out.error.as_deref(), Some("http-429"));
    assert_eq!(server.paths(), vec!["/api/oauth/usage"]);
}
