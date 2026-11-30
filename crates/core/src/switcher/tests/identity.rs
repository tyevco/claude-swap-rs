//! Identity checks, the capture guards, the active-read verdict and token
//! status lines. Ports `test_switcher.py`'s `_token_status_lines` tests and
//! `test_lineage_key_binds_the_stored_email_too`, and
//! `test_macos_keychain_contract.py`'s verdict-isolation tests. The capture
//! guards' end-to-end tests (`test_add_account_identity.py`) go through
//! `add_account`, a later slice; the cases below call the guards directly.

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;

use crate::credentials::ActiveCredentials;
use crate::oauth::Identity;
use crate::switcher::AccountInfoRow;
use crate::switcher::format::label_token_status;
use crate::switcher::testkit::*;
use crate::{Error, pyjson};

fn row(number: i64, email: &str, org_uuid: &str, is_active: bool, creds: &str) -> AccountInfoRow {
    AccountInfoRow {
        number,
        email: email.into(),
        org_name: String::new(),
        org_uuid: org_uuid.into(),
        is_active,
        credentials: creds.into(),
        alias: String::new(),
    }
}

fn profile(h: &Harness, num: &str, email: &str, creds: &str, identity: Option<&str>) {
    let dir = h.sw.session_dir(num, email);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".credentials.json"), creds).unwrap();
    if let Some(who) = identity {
        std::fs::write(
            dir.join(".claude.json"),
            pyjson::dumps(&json!({"oauthAccount": {"emailAddress": who}})),
        )
        .unwrap();
    }
}

// -- _token_status_lines ---------------------------------------------------------

#[test]
fn token_status_lines_for_active_account_use_active_profile() {
    let h = Harness::new();
    let creds = h.oauth_creds("sk-active", 3600.0);
    let now = h.env.clock.now();
    let lines =
        h.sw.token_status_lines(&row(1, "active@example.com", "", true, &creds));
    assert_eq!(
        lines,
        vec![label_token_status("active profile", &creds, now).unwrap()]
    );
    assert!(lines[0].starts_with("active profile: fresh, refresh token yes"));
}

#[test]
fn token_status_lines_preserve_api_key_silence() {
    let h = Harness::new();
    profile(
        &h,
        "2",
        "key@example.com",
        &h.oauth_creds("sk-s", 60.0),
        None,
    );
    let lines =
        h.sw.token_status_lines(&row(2, "key@example.com", "", false, "sk-ant-api03-test"));
    assert!(lines.is_empty());
}

#[test]
fn token_status_lines_prefer_matching_session_profile_then_backup() {
    let h = Harness::new();
    let session = h.oauth_creds("sk-session", 3600.0);
    let backup = h.oauth_creds("sk-backup", -3600.0);
    profile(
        &h,
        "2",
        "inactive@example.com",
        &session,
        Some("inactive@example.com"),
    );
    let lines =
        h.sw.token_status_lines(&row(2, "inactive@example.com", "org-2", false, &backup));
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("session profile: fresh, refresh token yes"));
    assert!(lines[1].starts_with("stored backup: expired, refresh token yes"));
}

#[test]
fn token_status_lines_ignore_drifted_session_profile() {
    let h = Harness::new();
    let backup = h.oauth_creds("sk-backup", -3600.0);
    profile(
        &h,
        "2",
        "inactive@example.com",
        &h.oauth_creds("sk-session", 3600.0),
        Some("someone-else@example.com"),
    );
    let lines =
        h.sw.token_status_lines(&row(2, "inactive@example.com", "org-2", false, &backup));
    assert_eq!(lines[0], "session profile: ignored (different account)");
    assert!(lines[1].starts_with("stored backup: expired, refresh token yes"));
    assert_eq!(lines.len(), 2);
}

#[test]
fn token_status_lines_without_session_show_only_backup() {
    let h = Harness::new();
    let backup = h.oauth_creds("sk-backup", 3600.0);
    let lines =
        h.sw.token_status_lines(&row(2, "inactive@example.com", "org-2", false, &backup));
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("stored backup: fresh, refresh token yes"));
}

#[test]
fn token_status_lines_are_read_only() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    profile(
        &h,
        "2",
        "inactive@example.com",
        &h.oauth_creds("sk-session", 3600.0),
        Some("inactive@example.com"),
    );
    let posted = h.refresh_returns(crate::oauth::RefreshOutcome::failed("must-not-post"));
    let live = h.home.join(".claude").join(".credentials.json");
    h.sw.token_status_lines(&row(
        2,
        "inactive@example.com",
        "org-2",
        false,
        &h.oauth_creds("sk-backup", -3600.0),
    ));
    assert!(posted.lock().unwrap().is_empty());
    assert!(!live.exists());
    assert_eq!(
        h.sw.read_account_credentials("2", "inactive@example.com"),
        ""
    );
}

// -- identity ---------------------------------------------------------------------

#[test]
fn lineage_key_binds_the_stored_email_too() {
    // Add-token records keep org and uuid blank, so a stored-email change is
    // the only identity marker a re-creation moves.
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["1"]["email"] = json!("test@example.com");
    data["accounts"]["1"]
        .as_object_mut()
        .unwrap()
        .remove("uuid");
    h.write_sequence(&data);
    let before = h.sw.lineage_key("1", "test@example.com", "fp").unwrap();
    let mut data = h.seq();
    data["accounts"]["1"]["email"] = json!("new@example.com");
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    assert_ne!(
        h.sw.lineage_key("1", "test@example.com", "fp").unwrap(),
        before
    );
}

#[test]
fn live_identity_matches_compares_the_org_too() {
    let h = Harness::new();
    h.mock_org_claude_config();
    assert!(h.sw.live_identity_matches("user@example.com", "org-uuid-5678"));
    assert!(!h.sw.live_identity_matches("user@example.com", ""));
    assert!(
        !h.sw
            .live_identity_matches("other@example.com", "org-uuid-5678")
    );
    std::fs::remove_file(h.home.join(".claude.json")).unwrap();
    assert!(
        !h.sw
            .live_identity_matches("user@example.com", "org-uuid-5678")
    );
}

#[test]
fn default_login_from_another_profile() {
    let other = tempfile::tempdir().unwrap();
    let h = Harness::with_env(crate::Platform::Linux, |env| {
        env.with_var("CLAUDE_CONFIG_DIR", other.path())
    });
    // Not from another profile while the default config is absent.
    assert!(
        !h.sw
            .is_default_login_from_another_profile("test@example.com", "")
    );
    h.mock_claude_config();
    assert!(h.sw.is_default_login_from_another_profile("test@example.com", ""));
    assert!(
        !h.sw
            .is_default_login_from_another_profile("test@example.com", "org")
    );

    // Reading the default profile itself: never "another".
    let plain = Harness::new();
    plain.mock_claude_config();
    assert!(
        !plain
            .sw
            .is_default_login_from_another_profile("test@example.com", "")
    );
}

fn identity(uuid: &str, email: Option<&str>, org: Option<&str>) -> Identity {
    Identity {
        uuid: uuid.into(),
        email: email.map(Into::into),
        organization_uuid: org.map(Into::into),
    }
}

#[test]
fn resolved_identity_is_uuid_first() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data_with_org());
    let m = |r: &Identity| h.sw.resolved_matches_slot_identity("1", r).unwrap();
    assert_eq!(m(&identity("user-uuid", None, None)), Some(true));
    assert_eq!(
        m(&identity("user-uuid", None, Some("org-uuid-5678"))),
        Some(true)
    );
    // The org corroborates: a uuid match under another org is another account.
    assert_eq!(
        m(&identity("user-uuid", None, Some("org-other"))),
        Some(false)
    );
    assert_eq!(
        m(&identity(
            "someone",
            Some("user@example.com"),
            Some("org-uuid-5678")
        )),
        Some(false)
    );
}

#[test]
fn resolved_identity_without_a_stored_uuid() {
    let h = Harness::new();
    let mut data = sample_sequence_data_with_org();
    data["accounts"]["1"]["uuid"] = json!("");
    h.write_sequence(&data);
    let m = |r: &Identity| h.sw.resolved_matches_slot_identity("1", r).unwrap();
    // A missing resolved org is indistinguishable from personal: unverifiable.
    assert_eq!(m(&identity("r-uuid", Some("user@example.com"), None)), None);
    assert_eq!(
        m(&identity("r-uuid", Some("user@example.com"), Some(""))),
        Some(false)
    );
    assert_eq!(m(&identity("r-uuid", None, None)), None);
    assert_eq!(m(&identity("r-uuid", Some("x@example.com"), None)), None);
    assert_eq!(
        m(&identity("r-uuid", Some("x@example.com"), Some(""))),
        Some(false)
    );
    assert_eq!(
        h.record("1")["uuid"],
        "",
        "nothing affirmed, nothing recorded"
    );
    // An exact (email, org) match affirms and records the uuid.
    assert_eq!(
        m(&identity(
            "r-uuid",
            Some("user@example.com"),
            Some("org-uuid-5678")
        )),
        Some(true)
    );
    assert_eq!(h.record("1")["uuid"], "r-uuid");
}

// -- capture guards ---------------------------------------------------------------

const EMAIL: &str = "user@example.com";

fn live_creds(h: &Harness, at: &str, expires_in_s: f64) -> String {
    h.oauth_creds(at, expires_in_s)
}

#[test]
fn a_wiped_credential_is_refused() {
    let h = Harness::new();
    let wiped = pyjson::dumps(&json!({"claudeAiOauth": {"accessToken": "", "refreshToken": ""}}));
    let err =
        h.sw.reject_foreign_credential_capture(&wiped, EMAIL, "", "")
            .unwrap_err();
    assert!(matches!(&err, Error::Config(m) if m.contains("no access or refresh token")));
}

#[test]
fn unresolvable_ownership_registers_with_a_notice() {
    let h = Harness::new();
    let lookups = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = lookups.clone();
    h.on_profile(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        None
    });
    let cases = [
        (
            pyjson::dumps(&json!({"claudeAiOauth": {"refreshToken": "rt"}})),
            "no access token to resolve",
        ),
        (
            live_creds(&h, "sk-old", -60.0),
            "the access token is expired",
        ),
        (
            live_creds(&h, "sk", 3600.0),
            "the identity lookup did not resolve",
        ),
    ];
    for (creds, why) in cases {
        let out =
            h.sw.reject_foreign_credential_capture(&creds, EMAIL, "", "uuid")
                .unwrap();
        assert_eq!(out, creds);
        let printed = h.stdout();
        assert!(
            printed.contains("Notice:") && printed.contains(why),
            "{printed}"
        );
    }
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        1,
        "only a live token is looked up"
    );
}

#[test]
fn a_foreign_uuid_is_refused_and_a_matching_one_checks_the_org() {
    let h = Harness::new();
    let creds = live_creds(&h, "sk", 3600.0);
    h.on_profile(|_| Some(identity("their-uuid", Some("x@example.com"), Some("org-a"))));
    let err =
        h.sw.reject_foreign_credential_capture(&creds, EMAIL, "org-a", "my-uuid")
            .unwrap_err();
    assert!(matches!(&err, Error::Config(m) if m.contains("resolves to account their-uuid")));

    // The uuid matches although the email changed: accepted.
    assert_eq!(
        h.sw.reject_foreign_credential_capture(&creds, EMAIL, "org-a", "their-uuid")
            .unwrap(),
        creds
    );
    // A matching uuid does not excuse a different org.
    let err =
        h.sw.reject_foreign_credential_capture(&creds, EMAIL, "", "their-uuid")
            .unwrap_err();
    assert!(matches!(&err, Error::Config(m)
        if m.contains("belongs to organization org-a") && m.contains("names your personal account")));
}

#[test]
fn without_a_uuid_the_email_decides() {
    let h = Harness::new();
    let creds = live_creds(&h, "sk", 3600.0);
    h.on_profile(|_| Some(identity("u", Some("User@Example.com"), None)));
    // Case-insensitive, and an absent org is unverifiable.
    assert_eq!(
        h.sw.reject_foreign_credential_capture(&creds, EMAIL, "org-a", "")
            .unwrap(),
        creds
    );
    h.on_profile(|_| Some(identity("u", Some("other@example.com"), Some(""))));
    let err =
        h.sw.reject_foreign_credential_capture(&creds, EMAIL, "", "")
            .unwrap_err();
    assert!(matches!(&err, Error::Config(m) if m.contains("resolves to other@example.com")));
    h.on_profile(|_| Some(identity("u", None, Some(""))));
    assert!(
        h.sw.reject_foreign_credential_capture(&creds, EMAIL, "", "")
            .is_ok()
    );
    assert!(h.stdout().contains("carries no address"));
}

#[test]
fn credential_drift_since_verify() {
    let h = Harness::new();
    let verified = live_creds(&h, "sk-a", 3600.0);
    // Nothing readable: unverifiable, not a refusal.
    h.sw.reject_credential_drift_since_verify(&verified)
        .unwrap();
    h.sw.write_credentials(&verified).unwrap();
    h.sw.reject_credential_drift_since_verify(&verified)
        .unwrap();
    // An access-token-only rotation is the same lineage.
    let same_lineage = pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "sk-b", "refreshToken": "rt-sk-a"}}));
    h.sw.write_credentials(&same_lineage).unwrap();
    h.sw.reject_credential_drift_since_verify(&verified)
        .unwrap();
    h.sw.write_credentials(&live_creds(&h, "sk-c", 3600.0))
        .unwrap();
    let err =
        h.sw.reject_credential_drift_since_verify(&verified)
            .unwrap_err();
    assert!(matches!(&err, Error::Config(m) if m.contains("rotated while it was being verified")));
}

#[test]
fn identity_drift_since_verify() {
    let h = Harness::new();
    h.mock_claude_config();
    let verified = (
        "test@example.com".to_owned(),
        String::new(),
        "test-uuid-1234".to_owned(),
    );
    h.sw.reject_identity_drift_since_verify(&verified).unwrap();
    h.mock_org_claude_config();
    let err =
        h.sw.reject_identity_drift_since_verify(&verified)
            .unwrap_err();
    assert!(matches!(&err, Error::Config(m)
        if m.contains("changed while test@example.com was being verified (now user@example.com)")));
    std::fs::remove_file(h.home.join(".claude.json")).unwrap();
    let err =
        h.sw.reject_identity_drift_since_verify(&verified)
            .unwrap_err();
    assert!(matches!(&err, Error::Config(m) if m.contains("(now unknown)")));
}

#[test]
fn a_live_api_key_is_not_captured_as_oauth() {
    let h = Harness::new();
    assert!(matches!(
        h.sw.reject_live_api_key_capture("sk-ant-api03-xyz"),
        Err(Error::Validation(m)) if m.contains("add-token")
    ));
    h.sw.reject_live_api_key_capture(&live_creds(&h, "sk", 60.0))
        .unwrap();
}

#[test]
fn cross_kind_collision_is_refused() {
    let h = Harness::new();
    api_key_slot(&h);
    // Same kind: fine.
    h.sw.reject_cross_kind_collision("key@token.local", true)
        .unwrap();
    let err =
        h.sw.reject_cross_kind_collision("key@token.local", false)
            .unwrap_err();
    assert!(matches!(&err, Error::Validation(m)
        if m.contains("already exists as an API-key account (slot 1); cannot add it as an OAuth account")));
    // An email nobody holds.
    h.sw.reject_cross_kind_collision("new@token.local", false)
        .unwrap();
}

fn api_key_slot(h: &Harness) {
    h.write_sequence(&json!({
        "activeAccountNumber": 1, "lastUpdated": "", "sequence": [1],
        "accounts": {"1": {"email": "key@token.local", "organizationUuid": "", "kind": "api_key"}},
    }));
}

// -- the active-read verdict ------------------------------------------------------

fn degraded() -> ActiveCredentials {
    ActiveCredentials {
        value: Some(String::new()),
        keychain_unavailable: true,
        degraded: true,
    }
}

#[test]
fn a_thread_that_never_read_has_a_clean_verdict() {
    let h = Harness::new();
    let v = h.sw.active_verdict();
    assert_eq!(v.value.as_deref(), Some(""));
    assert!(!h.sw.active_read_degraded());
    assert!(!h.sw.active_keychain_unavailable());
    assert!(!h.sw.active_read_unreadable());
    h.sw.record_active_verdict(Some(ActiveCredentials {
        value: None,
        keychain_unavailable: false,
        degraded: false,
    }));
    assert!(h.sw.active_read_unreadable());
    h.sw.record_active_verdict(None);
    assert!(!h.sw.active_read_unreadable());
}

#[test]
fn the_active_verdict_crosses_the_fetch_pool() {
    let h = Harness::new();
    h.sw.record_active_verdict(Some(degraded()));
    let sw = &h.sw;
    let fetch = sw.with_active_verdict(|_: ()| sw.active_verdict().degraded);
    let seen = std::thread::scope(|s| s.spawn(|| fetch(())).join().unwrap());
    assert!(
        seen,
        "a pool worker saw a clean verdict where the build recorded a degraded one"
    );
}

#[test]
fn the_active_verdict_is_not_shared_across_tui_lanes() {
    let h = Harness::new();
    let stop = AtomicBool::new(false);
    let mut lost = 0;
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                h.sw.record_active_verdict(None);
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
        });
        for _ in 0..60 {
            h.sw.record_active_verdict(Some(degraded()));
            std::thread::sleep(std::time::Duration::from_millis(4));
            if !h.sw.active_verdict().degraded {
                lost += 1;
            }
        }
        stop.store(true, Ordering::SeqCst);
    });
    assert_eq!(
        lost, 0,
        "{lost} of 60 active verdicts were erased by a second lane"
    );
}
