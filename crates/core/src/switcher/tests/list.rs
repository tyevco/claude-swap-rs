//! `list`, `status` and the first-run prompt. Ports `test_switcher.py`'s
//! `TestListAccountsUsage` (the `list_accounts` cases; the token-status line
//! cases are in `collect`), `TestStatus`, `TestStatusCache`,
//! `TestListAccountsOrgDisplay` and `TestDisableEnableAccount`'s list
//! marker, and the `list_accounts` / `status` cases of `test_json_output.py`.
//! The `(fallback)` marker is new.
//!
//! Python patches the HTTP layer or `try_fetch_usage_for_account`; here the
//! usage request is the harness hook.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::clock::FakeClock;
use crate::credentials::ActiveCredentials;
use crate::oauth::UsageOutcome;
use crate::settings::settings_path;
use crate::switcher::testkit::*;
use crate::usage_store::{FetchRecord, Identities};
use crate::{Platform, pyjson};

fn active_reads(h: &Harness, creds: &str) {
    h.active_reads(ActiveCredentials {
        value: Some(creds.to_owned()),
        keychain_unavailable: false,
        degraded: false,
    });
}

fn tok(token: &str) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {"accessToken": token}}))
}

/// Two managed accounts (slot 1 `test@example.com`, live), both with a
/// stored login.
fn two_with(h: &Harness, edit: impl FnOnce(&mut Value)) {
    h.on_profile(|_| None);
    let mut data = sample_sequence_data();
    data["accounts"]["1"]["email"] = json!("test@example.com");
    edit(&mut data);
    h.write_sequence(&data);
    h.mock_claude_config();
    active_reads(h, &tok("sk-active"));
    for (num, v) in data["accounts"].as_object().unwrap() {
        h.sw.write_account_credentials(num, v["email"].as_str().unwrap(), &tok("sk-backup"))
            .unwrap();
    }
}

fn two(h: &Harness) {
    two_with(h, |_| {});
}

fn ok(usage: Value) -> UsageOutcome {
    UsageOutcome {
        usage: Some(usage),
        ..Default::default()
    }
}

fn none() -> UsageOutcome {
    UsageOutcome::default()
}

fn ids2() -> Identities {
    [
        (
            "1".to_owned(),
            ("test@example.com".to_owned(), String::new()),
        ),
        (
            "2".to_owned(),
            ("account2@example.com".to_owned(), String::new()),
        ),
    ]
    .into()
}

fn record(h: &Harness, num: &str, usage: Value) {
    h.sw.usage_store()
        .record(
            &[(
                num.to_owned(),
                FetchRecord {
                    usage: Some(usage),
                    ..Default::default()
                },
            )]
            .into(),
            &ids2(),
            None,
            None,
        )
        .unwrap();
}

fn list(h: &Harness) -> String {
    assert!(h.sw.list_accounts(false, false, None).unwrap().is_none());
    h.stdout()
}

// -- the human view ------------------------------------------------------------

#[test]
fn list_shows_usage() {
    let h = Harness::new();
    two(&h);
    h.usage_returns(ok(
        json!({"five_hour": {"pct": 10.0}, "seven_day": {"pct": 50.0}}),
    ));
    let out = list(&h);
    assert!(out.contains("Accounts:"));
    assert!(out.contains("test@example.com (active)"), "{out}");
    assert!(out.contains("account2@example.com"));
    assert!(out.contains("├ 5h:") && out.contains("└ 7d:"), "{out}");
    assert!(out.contains("10%") && out.contains("50%"));
}

#[test]
fn list_org_tag_follows_ui_org_tag() {
    for (mode, tagged) in [
        ("auto", vec!["orgA", "orgB"]),
        ("on", vec!["orgA", "orgB", "solo"]),
        ("off", vec![]),
    ] {
        let h = Harness::new();
        two_with(&h, |d| {
            for (num, email, org) in [
                ("1", "dup@example.com", "orgA"),
                ("2", "dup@example.com", "orgB"),
                ("3", "solo@example.com", "solo"),
            ] {
                d["accounts"][num] = json!({"email": email, "uuid": format!("uuid-{num}"),
                    "added": "2024-01-01T00:00:00Z", "organizationUuid": format!("org-{num}"),
                    "organizationName": org});
            }
            d["sequence"] = json!([1, 2, 3]);
        });
        std::fs::write(
            settings_path(&h.sw.backup_dir),
            pyjson::dumps(&json!({"ui": {"orgTag": mode}})),
        )
        .unwrap();
        h.usage_returns(none());
        let out = list(&h);
        let shown: Vec<&str> = ["orgA", "orgB", "solo"]
            .into_iter()
            .filter(|o| out.contains(&format!("[{o}]")))
            .collect();
        assert_eq!(shown, tagged, "{mode}");
        assert_eq!(
            out.contains("  3: solo@example.com\n"),
            mode != "on",
            "{mode}"
        );
    }
}

#[test]
fn list_shows_alias_before_email() {
    let h = Harness::new();
    two_with(&h, |d| d["accounts"]["1"]["alias"] = json!("dev"));
    h.usage_returns(none());
    let out = list(&h);
    assert!(
        out.contains("  1: dev (test@example.com) (active)"),
        "{out}"
    );
    assert!(out.contains("  2: account2@example.com"));
    assert!(!out.contains("(account2@example.com)"));
}

#[test]
fn list_marks_disabled_and_fallback_accounts() {
    let h = Harness::new();
    two_with(&h, |d| {
        d["accounts"]["3"] = json!({"email": "three@example.com", "uuid": "uuid-3",
            "added": "2024-01-01T00:00:00Z"});
        d["sequence"] = json!([1, 2, 3]);
    });
    h.sw.set_account_disabled("2", true).unwrap();
    h.sw.set_account_fallback("3", true).unwrap();
    h.stdout();
    h.usage_returns(none());
    let out = list(&h);
    assert!(
        out.contains("  2: account2@example.com (disabled)"),
        "{out}"
    );
    assert!(out.contains("  3: three@example.com (fallback)"), "{out}");
    assert!(!out.contains("test@example.com (active) (fallback)"));
}

#[test]
fn a_disabled_fallback_account_shows_both_markers() {
    let h = Harness::new();
    two(&h);
    h.sw.set_account_fallback("2", true).unwrap();
    h.sw.set_account_disabled("2", true).unwrap();
    h.stdout();
    h.usage_returns(none());
    assert!(list(&h).contains("  2: account2@example.com (disabled) (fallback)"));
}

#[test]
fn list_no_credentials() {
    let h = Harness::new();
    two(&h);
    active_reads(&h, "");
    h.sw.delete_account_credentials_strict("2", "account2@example.com")
        .unwrap();
    h.sw.delete_account_credentials_strict("1", "test@example.com")
        .unwrap();
    let calls = h.usage_returns(none());
    let out = list(&h);
    assert!(out.contains("no credentials"), "{out}");
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn list_fetches_the_active_row_as_active() {
    let h = Harness::new();
    two(&h);
    let calls = h.usage_returns(none());
    list(&h);
    let calls = calls.lock().unwrap();
    assert!(calls.iter().any(|(n, _, active)| n == "1" && *active));
    assert!(calls.iter().any(|(n, _, active)| n == "2" && !*active));
}

#[test]
fn list_shows_token_status_when_requested() {
    let h = Harness::new();
    two(&h);
    h.usage_returns(none());
    h.sw.list_accounts(true, false, None).unwrap();
    let out = h.stdout();
    assert!(out.contains("active profile:"), "{out}");
    assert!(out.contains("stored backup:"), "{out}");
}

#[test]
fn list_uses_cached_usage() {
    let h = Harness::new();
    two(&h);
    record(
        &h,
        "1",
        json!({"five_hour": {"pct": 25}, "seven_day": {"pct": 60}}),
    );
    record(
        &h,
        "2",
        json!({"five_hour": {"pct": 80}, "seven_day": {"pct": 90}}),
    );
    let calls = h.usage_returns(none());
    let out = list(&h);
    assert!(calls.lock().unwrap().is_empty(), "served from the store");
    assert!(out.contains("25%") && out.contains("80%"), "{out}");
}

fn clocked() -> (Harness, Arc<FakeClock>) {
    let clock = Arc::new(FakeClock::new());
    let c = clock.clone();
    (
        Harness::with_env(Platform::Linux, move |e| e.with_clock(c)),
        clock,
    )
}

#[test]
fn list_refetches_stale_entries() {
    let (h, clock) = clocked();
    two(&h);
    record(&h, "1", json!({"five_hour": {"pct": 25}}));
    clock.advance(Duration::from_secs(400));
    let calls = h.usage_returns(ok(
        json!({"five_hour": {"pct": 10}, "seven_day": {"pct": 50}}),
    ));
    let out = list(&h);
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert!(out.contains("10%"));
    assert!(!out.contains("25%"), "{out}");
}

#[test]
fn on_demand_pass_persists_poll_plans() {
    let h = Harness::new();
    two(&h);
    h.usage_returns(ok(
        json!({"five_hour": {"pct": 10}, "seven_day": {"pct": 50}}),
    ));
    list(&h);
    let entries = h.sw.usage_store().entries::<&str>(&ids2(), &[]);
    for num in ["1", "2"] {
        assert!(entries[num].next_poll_at.is_some(), "{num}");
        assert!(entries[num].poll_interval_s.is_some(), "{num}");
    }
}

#[test]
fn an_empty_fetch_set_serves_the_store_without_fetching() {
    let h = Harness::new();
    two(&h);
    let calls = h.usage_returns(none());
    h.sw.list_accounts(false, false, Some(&Default::default()))
        .unwrap();
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn list_warns_about_duplicate_accounts_but_never_lists_safety_copies() {
    let h = Harness::new();
    two_with(&h, |d| d["accounts"]["2"]["uuid"] = json!("uuid-1"));
    h.usage_returns(none());
    h.sw.store()
        .write_unclaimed_credential(&tok("sk-orphan"), Default::default())
        .unwrap();
    let out = list(&h);
    assert!(out.contains("Account-1") && out.contains("Account-2"));
    assert!(!out.to_lowercase().contains("unclaimed"));
    assert!(!out.to_lowercase().contains("safety"));
}

// -- JSON ----------------------------------------------------------------------

#[test]
fn list_json_without_a_roster_is_an_empty_list() {
    let h = Harness::new();
    let payload = h.sw.list_accounts(false, true, None).unwrap().unwrap();
    assert_eq!(
        payload,
        json!({"schemaVersion": 1, "activeAccountNumber": null, "accounts": []})
    );
    assert_eq!(h.stdout(), "");
}

#[test]
fn list_json_rows_carry_active_disabled_and_fallback() {
    let h = Harness::new();
    two(&h);
    h.sw.set_account_fallback("2", true).unwrap();
    h.stdout();
    h.usage_returns(ok(
        json!({"five_hour": {"pct": 10.0}, "seven_day": {"pct": 50.0}}),
    ));
    let payload = h.sw.list_accounts(false, true, None).unwrap().unwrap();
    assert_eq!(h.stdout(), "", "JSON mode prints nothing");
    assert_eq!(payload["schemaVersion"], 1);
    assert_eq!(payload["activeAccountNumber"], 1);
    let rows = payload["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["number"], 1);
    assert_eq!(rows[0]["active"], true);
    assert_eq!(rows[0]["usageStatus"], "ok");
    assert_eq!(rows[1]["fallback"], true);
    assert!(rows[0].get("fallback").is_none());
    assert!(payload.get("unclaimedCredentials").is_none());
}

#[test]
fn list_json_lists_safety_copy_ids() {
    let h = Harness::new();
    two(&h);
    h.usage_returns(none());
    let id =
        h.sw.store()
            .write_unclaimed_credential(&tok("sk-orphan"), Default::default())
            .unwrap();
    let payload = h.sw.list_accounts(false, true, None).unwrap().unwrap();
    assert_eq!(payload["unclaimedCredentials"], json!([id]));
}

// -- the first run --------------------------------------------------------------

#[test]
fn first_run_offers_to_add_the_live_account() {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.mock_claude_config();
    h.mock_credentials_file();
    h.input().push("");
    let out = list(&h);
    assert!(out.contains("No accounts are managed yet."));
    assert!(out.contains("Add current account (test@example.com) to managed list? [Y/n]"));
    assert_eq!(h.record("1")["email"], "test@example.com");
}

#[test]
fn first_run_can_be_declined_and_end_of_input_declines() {
    for answer in [Some("n"), None] {
        let h = Harness::new();
        h.mock_claude_config();
        if let Some(a) = answer {
            h.input().push(a);
        }
        assert!(list(&h).contains("Setup cancelled"));
        assert!(!h.sw.sequence_file.exists());
    }
}

#[test]
fn first_run_without_a_login_says_so() {
    let h = Harness::new();
    assert!(list(&h).contains("No active Claude account found. Please log in first."));
}

// -- status ----------------------------------------------------------------------

fn status(h: &Harness) -> String {
    assert!(h.sw.status(false).unwrap().is_none());
    h.stdout()
}

#[test]
fn status_no_account() {
    let h = Harness::new();
    assert!(status(&h).contains("No active Claude account"));
    assert_eq!(
        h.sw.status(true).unwrap().unwrap(),
        json!({"schemaVersion": 1, "active": null})
    );
}

#[test]
fn status_unmanaged_account() {
    let h = Harness::new();
    h.mock_claude_config();
    assert!(status(&h).contains("test@example.com (not managed)"));
    assert_eq!(
        h.sw.status(true).unwrap().unwrap(),
        json!({"schemaVersion": 1, "active": {"email": "test@example.com", "managed": false}})
    );
    // A roster that does not hold the live account is the same answer.
    h.write_sequence(&sample_sequence_data());
    assert!(status(&h).contains("(not managed)"));
    assert_eq!(
        h.sw.status(true).unwrap().unwrap()["active"]["managed"],
        false
    );
}

#[test]
fn status_managed_account() {
    let h = Harness::new();
    two(&h);
    h.usage_returns(ok(
        json!({"five_hour": {"pct": 10.0}, "seven_day": {"pct": 50.0}}),
    ));
    let out = status(&h);
    assert!(
        out.contains("Status: Account-1 (test@example.com)"),
        "{out}"
    );
    assert!(out.contains("Total managed accounts: 2"));
    assert!(out.contains("10%") && out.contains("50%"));
}

#[test]
fn status_json_managed_account() {
    let h = Harness::new();
    two_with(&h, |d| d["accounts"]["1"]["alias"] = json!("dev"));
    h.usage_returns(ok(
        json!({"five_hour": {"pct": 10.0}, "seven_day": {"pct": 50.0}}),
    ));
    let payload = h.sw.status(true).unwrap().unwrap();
    assert_eq!(h.stdout(), "");
    assert_eq!(payload["totalManagedAccounts"], 2);
    let active = &payload["active"];
    assert_eq!(active["number"], 1);
    assert_eq!(active["email"], "test@example.com");
    assert_eq!(active["managed"], true);
    assert_eq!(active["isOrganization"], false);
    assert_eq!(active["alias"], "dev");
    assert_eq!(active["usageStatus"], "ok");
    assert!(active["usage"].is_object());
}

#[test]
fn status_json_unavailable_usage_carries_failure_fields() {
    let h = Harness::new();
    two(&h);
    h.usage_returns(UsageOutcome {
        error: Some("http-500".into()),
        ..Default::default()
    });
    let payload = h.sw.status(true).unwrap().unwrap();
    assert_eq!(payload["active"]["usageStatus"], "unavailable");
    assert_eq!(payload["active"]["usage"], Value::Null);
}

#[test]
fn status_org_tag_follows_ui_org_tag() {
    for (mode, other, tagged) in [
        ("auto", "other@example.com", false),
        ("auto", "test@example.com", true),
        ("on", "other@example.com", true),
        ("off", "test@example.com", false),
    ] {
        let h = Harness::new();
        two_with(&h, |d| {
            d["accounts"]["1"]["organizationUuid"] = json!("");
            d["accounts"]["1"]["organizationName"] = json!("orgA");
            d["accounts"]["2"]["email"] = json!(other);
            d["accounts"]["2"]["organizationUuid"] = json!("org-2");
            d["accounts"]["2"]["organizationName"] = json!("orgB");
        });
        std::fs::write(
            settings_path(&h.sw.backup_dir),
            pyjson::dumps(&json!({"ui": {"orgTag": mode}})),
        )
        .unwrap();
        h.usage_returns(none());
        let out = status(&h);
        assert_eq!(out.contains("[orgA]"), tagged, "{mode} {other}: {out}");
        assert_eq!(
            out.contains("(test@example.com)"),
            !tagged,
            "{mode} {other}"
        );
    }
}

#[test]
fn status_uses_cached_usage() {
    let h = Harness::new();
    two(&h);
    record(
        &h,
        "1",
        json!({"five_hour": {"pct": 25}, "seven_day": {"pct": 60}}),
    );
    let calls = h.usage_returns(none());
    let out = status(&h);
    assert!(calls.lock().unwrap().is_empty());
    assert!(out.contains("25%") && out.contains("60%"), "{out}");
}

#[test]
fn status_fetches_with_is_active_true() {
    let h = Harness::new();
    two(&h);
    let usage = json!({"five_hour": {"pct": 10}, "seven_day": {"pct": 50}});
    let calls = h.usage_returns(ok(usage.clone()));
    let out = status(&h);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "1");
    assert!(calls[0].2, "is_active");
    assert!(out.contains("10%"));
    let entry = &h.sw.usage_store().entries::<&str>(&ids2(), &[])["1"];
    assert_eq!(entry.last_good.as_ref(), Some(&usage));
}

#[test]
fn status_preserves_other_accounts_in_cache() {
    let h = Harness::new();
    two(&h);
    record(&h, "2", json!({"five_hour": {"pct": 80}}));
    let usage = json!({"five_hour": {"pct": 10}});
    h.usage_returns(ok(usage.clone()));
    status(&h);
    let entries = h.sw.usage_store().entries::<&str>(&ids2(), &[]);
    assert_eq!(entries["1"].last_good.as_ref(), Some(&usage));
    assert_eq!(
        entries["2"].last_good.as_ref(),
        Some(&json!({"five_hour": {"pct": 80}}))
    );
}

#[test]
fn list_json_reports_login_expiry_from_the_stored_credential() {
    let h = Harness::new();
    two(&h);
    h.sw.write_account_credentials(
        "2",
        "account2@example.com",
        &pyjson::dumps(&json!({"claudeAiOauth": {"accessToken": "sk-backup",
            "refreshTokenExpiresAt": 1_791_421_596_865_i64}})),
    )
    .unwrap();
    h.usage_returns(none());
    let payload = h.sw.list_accounts(false, true, None).unwrap().unwrap();
    let rows = payload["accounts"].as_array().unwrap();
    assert!(rows[0].get("loginExpiresAt").is_none());
    assert_eq!(rows[1]["loginExpiresAt"], "2026-10-08T01:06:36Z");
}

#[test]
fn list_json_usage_status_no_credentials_and_unavailable() {
    let h = Harness::new();
    two_with(&h, |d| d["accounts"]["1"]["alias"] = json!("dev"));
    h.sw.delete_account_credentials_strict("2", "account2@example.com")
        .unwrap();
    h.usage_returns(none());
    let payload = h.sw.list_accounts(false, true, None).unwrap().unwrap();
    let rows = payload["accounts"].as_array().unwrap();
    assert_eq!(rows[0]["usageStatus"], "unavailable");
    assert_eq!(rows[0]["usage"], Value::Null);
    assert_eq!(rows[0]["alias"], "dev");
    assert_eq!(rows[1]["usageStatus"], "no_credentials");
    assert!(rows[1].get("alias").is_none());
}

#[test]
fn list_json_stale_usage_is_decision_gated() {
    for (age_s, expected) in [(100, "ok"), (400, "ok"), (4000, "unavailable")] {
        let (h, clock) = clocked();
        two(&h);
        record(&h, "1", json!({"five_hour": {"pct": 25.0}}));
        clock.advance(Duration::from_secs(age_s));
        h.usage_returns(UsageOutcome {
            error: Some("timeout".into()),
            ..Default::default()
        });
        let payload = h.sw.list_accounts(false, true, None).unwrap().unwrap();
        let row = &payload["accounts"][0];
        assert_eq!(row["usageStatus"], expected, "{age_s}");
        if expected == "ok" {
            assert_eq!(row["usage"]["fiveHour"]["pct"], 25.0);
            assert!(row["usageAgeSeconds"].as_f64().unwrap() >= age_s as f64);
            assert!(row.get("lastGoodUsage").is_none());
        } else {
            assert_eq!(row["usage"], Value::Null);
            assert!(row.get("usageFetchedAt").is_none());
            assert_eq!(row["lastGoodUsage"]["fiveHour"]["pct"], 25.0);
            assert!(row["lastGoodAgeSeconds"].as_f64().unwrap() >= age_s as f64);
            assert!(row["lastGoodFetchedAt"].as_str().unwrap().ends_with('Z'));
            assert_eq!(row["usageError"], "timeout");
            assert!(row["usageRetryAt"].as_str().unwrap().ends_with('Z'));
        }
    }
}

#[test]
fn status_json_stale_reading_reports_last_good_and_the_failure() {
    let (h, clock) = clocked();
    two(&h);
    record(&h, "1", json!({"five_hour": {"pct": 25.0}}));
    clock.advance(Duration::from_secs(4000));
    h.usage_returns(UsageOutcome {
        error: Some("timeout".into()),
        retry_after_s: Some(3600.0),
        ..Default::default()
    });
    let payload = h.sw.status(true).unwrap().unwrap();
    let active = &payload["active"];
    assert_eq!(active["usageStatus"], "unavailable");
    assert_eq!(active["usage"], Value::Null);
    assert_eq!(active["lastGoodUsage"]["fiveHour"]["pct"], 25.0);
    assert_eq!(active["usageError"], "timeout");
    assert!(active["usageRetryAt"].as_str().unwrap().ends_with('Z'));
}

// -- organizations and old rosters ---------------------------------------------

#[test]
fn list_shows_org_name_and_personal() {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.write_sequence(&sample_sequence_data_with_org());
    h.mock_org_claude_config();
    h.mock_credentials_file();
    h.usage_returns(none());
    let out = list(&h);
    assert!(out.contains("Acme Corp") && out.contains("personal") && out.contains("(active)"));
}

#[test]
fn active_account_detected_by_org_uuid() {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.write_sequence(&sample_sequence_data_with_org());
    h.mock_personal_claude_config();
    h.mock_credentials_file();
    h.usage_returns(none());
    let out = list(&h);
    let active: Vec<&str> = out.lines().filter(|l| l.contains("(active)")).collect();
    assert_eq!(active.len(), 1);
    assert!(active[0].contains("personal"), "{out}");
}

#[test]
fn status_and_list_after_upgrade_from_a_roster_without_org_fields() {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.write_sequence(&sample_sequence_data_pre_v06());
    std::fs::write(
        h.home.join(".claude.json"),
        pyjson::dumps(&json!({"oauthAccount": {"emailAddress": "user@example.com",
            "accountUuid": "user-uuid-1234", "organizationUuid": "org-uuid-live",
            "organizationName": "Live Org"}})),
    )
    .unwrap();
    h.sw.write_credentials(&tok("test-token")).unwrap();
    h.usage_returns(none());
    let out = status(&h);
    assert!(
        out.contains("Account-1") && !out.contains("not managed"),
        "{out}"
    );
    let out = list(&h);
    assert!(
        out.contains("user@example.com") && out.contains("(active)"),
        "{out}"
    );
}

#[test]
fn list_active_shows_keychain_unavailable_when_the_keychain_is_locked() {
    let h = Harness::on(Platform::MacOs);
    h.on_profile(|_| None);
    let mut data = sample_sequence_data();
    data["accounts"]["1"]["email"] = json!("test@example.com");
    h.write_sequence(&data);
    h.mock_claude_config();
    h.keychain.lock(true);
    h.usage_returns(none());
    let out = list(&h);
    h.keychain.lock(false);
    assert!(out.contains("test@example.com") && out.contains("(active)"));
    assert!(out.contains("keychain unavailable"), "{out}");
}
