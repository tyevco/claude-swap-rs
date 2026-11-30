//! The active account's locked refresh and the backup resync. Ports
//! `test_switcher.py`'s `TestActiveAccountRefresh`,
//! `TestActiveRefreshProvenance`, the active half of
//! `TestDegradedReadProvenance` and `TestActiveSlotStrikeParity`, and
//! `TestStoreResolutionParity::test_securestorage_env_refuses_consume`'s
//! active-path twin. Python patches `_read_credentials`,
//! `_read_account_credentials` and the writers; here the Linux live store
//! (`~/.claude/.credentials.json`) and the slot backup are real files.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::claude_locks::{config_lock_dir, credentials_lock_dir, oauth_refresh_lock_dir};
use crate::credentials::ActiveCredentials;
use crate::json_output::{
    USAGE_FOREIGN_CREDENTIAL, USAGE_KEYCHAIN_UNAVAILABLE, USAGE_NO_CREDENTIALS, USAGE_TOKEN_EXPIRED,
};
use crate::oauth::{self, Identity, RefreshOutcome, UsageOutcome};
use crate::switcher::Fault;
use crate::switcher::testkit::*;
use crate::usage_store::FetchRecord;
use crate::{Error, Platform, pyjson, testlog};

const EMAIL: &str = "test@example.com";

fn creds(at: &str, rt: &str, expires_at: i64) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": at, "refreshToken": rt, "expiresAt": expires_at}}))
}

/// `_EXPIRED`: an access token that expired in 1970.
fn expired() -> String {
    creds("sk-active", "rt-orig", 1000)
}

/// `_REFRESHED`.
fn refreshed() -> String {
    creds("sk-new", "rt-new", 9_999_999_999_000)
}

fn usage() -> serde_json::Value {
    json!({"five_hour": {"pct": 10}})
}

fn ok(c: &str) -> RefreshOutcome {
    RefreshOutcome {
        credentials: Some(c.to_owned()),
        ..Default::default()
    }
}

fn self_profile() -> Option<Identity> {
    Some(Identity {
        uuid: "uuid-1".into(),
        email: Some(EMAIL.into()),
        organization_uuid: None,
    })
}

/// `_switcher`: slot 1 is `test@example.com` (uuid-1), Claude Code is
/// logged in as it, the profile probe fails by default, and every usage
/// request succeeds.
fn setup() -> Harness {
    setup_on(Harness::new())
}

fn setup_on(h: Harness) -> Harness {
    let mut data = sample_sequence_data();
    data["accounts"]["1"]["email"] = json!(EMAIL);
    h.write_sequence(&data);
    h.mock_claude_config();
    h.on_profile(|_| None);
    h.usage_returns(UsageOutcome {
        usage: Some(usage()),
        ..Default::default()
    });
    h
}

fn live_path(h: &Harness) -> std::path::PathBuf {
    h.home.join(".claude").join(".credentials.json")
}

fn set_live(h: &Harness, c: &str) {
    std::fs::write(live_path(h), c).unwrap();
}

fn live(h: &Harness) -> String {
    std::fs::read_to_string(live_path(h)).unwrap_or_default()
}

fn set_backup(h: &Harness, c: &str) {
    h.sw.write_account_credentials("1", EMAIL, c).unwrap();
}

fn backup(h: &Harness) -> String {
    h.sw.read_account_credentials("1", EMAIL)
}

fn fetch(h: &Harness, c: &str) -> FetchRecord {
    h.sw.fetch_active_usage("1", EMAIL, c, "", None)
}

fn no_post(h: &Harness) -> Arc<Mutex<Vec<String>>> {
    h.refresh_returns(RefreshOutcome::failed("must-not-post"))
}

fn expired_sentinel() -> FetchRecord {
    FetchRecord::sentinel(USAGE_TOKEN_EXPIRED)
}

#[test]
fn expired_refreshes_under_locks_and_persists_both_stores() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    let env = h.env.clone();
    let held = Arc::new(Mutex::new(None));
    let seen = held.clone();
    h.on_refresh(move |_| {
        *seen.lock().unwrap() = Some((
            oauth_refresh_lock_dir(&env).is_dir(),
            credentials_lock_dir(&env).is_dir(),
            config_lock_dir(&env).is_dir(),
        ));
        ok(&refreshed())
    });
    let env = h.env.clone();
    h.on_usage(move |_, call| {
        assert!(call.is_active);
        assert_eq!(call.credentials, refreshed());
        // Every lock is released before the usage request.
        assert!(!oauth_refresh_lock_dir(&env).is_dir());
        assert!(!credentials_lock_dir(&env).is_dir());
        assert!(!config_lock_dir(&env).is_dir());
        UsageOutcome {
            usage: Some(usage()),
            ..Default::default()
        }
    });
    let rec = fetch(&h, &expired());
    assert_eq!(rec.usage, Some(usage()));
    assert_eq!(rec.sentinel, None);
    // The POST ran under both credential locks, not the config lock.
    assert_eq!(*held.lock().unwrap(), Some((true, true, false)));
    assert_eq!(live(&h), refreshed());
    assert_eq!(backup(&h), refreshed());
}

#[test]
fn the_active_refresh_is_bracketed_in_the_log() {
    for (outcome, ending) in [
        (ok(&refreshed()), "saved its successor ("),
        (
            RefreshOutcome::failed("transient"),
            "ended without a successor (transient).",
        ),
    ] {
        let h = setup();
        set_live(&h, &expired());
        set_backup(&h, &expired());
        h.refresh_returns(outcome);
        testlog::capture();
        fetch(&h, &expired());
        let info = testlog::at(log::Level::Info);
        assert!(
            info.iter()
                .any(|m| m.starts_with("Refresh starting for account 1 ("))
        );
        assert!(info.iter().any(|m| m.contains(ending)), "{info:?}");
        assert!(!testlog::text().contains("rt-orig"));
    }
}

#[test]
fn lock_reread_adopts_a_fresher_live_credential() {
    let h = setup();
    let fresh = creds("sk-cc", "rt-cc", 9_999_999_999_000);
    set_live(&h, &fresh);
    set_backup(&h, &expired());
    let posted = no_post(&h);
    let calls = h.usage_returns(UsageOutcome {
        usage: Some(usage()),
        ..Default::default()
    });
    let rec = fetch(&h, &expired());
    assert_eq!(rec.usage, Some(usage()));
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(calls.lock().unwrap()[0].1, fresh);
    // No verdict for that lineage: the backup waits for the next pass.
    assert_eq!(backup(&h), expired());
}

#[test]
fn adopting_a_cc_rotation_resyncs_the_slot_backup_when_verified() {
    let h = setup();
    let fresh = creds("sk-cc", "rt-cc", 9_999_999_999_000);
    set_live(&h, &fresh);
    set_backup(&h, &expired());
    h.sw.set_probe_verdict(
        "1",
        EMAIL,
        &oauth::credential_fingerprint(&fresh).unwrap(),
        true,
    );
    no_post(&h);
    fetch(&h, &expired());
    assert_eq!(backup(&h), fresh);
}

#[test]
fn adopting_a_known_foreign_credential_is_the_foreign_sentinel() {
    let h = setup();
    let fresh = creds("sk-x", "rt-x", 9_999_999_999_000);
    set_live(&h, &fresh);
    set_backup(&h, &expired());
    h.sw.set_probe_verdict(
        "1",
        EMAIL,
        &oauth::credential_fingerprint(&fresh).unwrap(),
        false,
    );
    let posted = no_post(&h);
    assert_eq!(
        fetch(&h, &expired()),
        FetchRecord::sentinel(USAGE_FOREIGN_CREDENTIAL)
    );
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(backup(&h), expired());
}

#[test]
fn lock_reread_never_adopts_a_wiped_live_credential() {
    let h = setup();
    set_live(
        &h,
        &pyjson::dumps(
            &json!({"claudeAiOauth": {"accessToken": "", "refreshToken": "",
            "expiresAt": 9_999_999_999_000_i64}}),
        ),
    );
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    let rec = fetch(&h, &expired());
    // A wiped live is neither the collector's read nor the backup lineage:
    // something is mutating the store, so nothing is consumed.
    assert_eq!(rec, expired_sentinel());
    assert!(posted.lock().unwrap().is_empty());
}

#[test]
fn a_moved_identity_is_never_clobbered() {
    let h = setup();
    set_live(&h, "sk-ant-api03-somebody-elses-key");
    set_backup(&h, &expired());
    std::fs::write(
        h.home.join(".claude.json"),
        r#"{"oauthAccount": {"emailAddress": "other@example.com", "accountUuid": "x"}}"#,
    )
    .unwrap();
    let posted = h.refresh_returns(ok(&refreshed()));
    assert_eq!(fetch(&h, &expired()), expired_sentinel());
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(live(&h), "sk-ant-api03-somebody-elses-key");
}

#[test]
fn identity_check_compares_organization_too() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    // Same email, but the slot is the org account and the live login is not.
    let rec =
        h.sw.fetch_active_usage("1", EMAIL, &expired(), "org-9", None);
    assert_eq!(rec, expired_sentinel());
    assert!(posted.lock().unwrap().is_empty());
}

#[test]
fn empty_live_with_matching_identity_still_recovers() {
    let h = setup();
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    let rec = fetch(&h, &expired());
    assert_eq!(rec.usage, Some(usage()));
    assert_eq!(*posted.lock().unwrap(), vec![expired()]);
    assert_eq!(live(&h), refreshed());
    assert_eq!(backup(&h), refreshed());
}

#[test]
fn a_held_consume_lock_defers_the_active_refresh() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    h.inject(|f| match f {
        Fault::ConsumeLock { .. } => Err(Error::Lock("held".into())),
        _ => Ok(()),
    });
    assert_eq!(fetch(&h, &expired()), expired_sentinel());
    assert!(posted.lock().unwrap().is_empty());
}

#[test]
fn filelock_contention_defers_instead_of_failing() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    h.inject(|f| match f {
        Fault::AccountLock => Err(Error::Lock("held".into())),
        _ => Ok(()),
    });
    assert_eq!(fetch(&h, &expired()), expired_sentinel());
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(live(&h), expired());
}

#[test]
fn an_unexpected_error_defers_never_fails() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    h.inject(|f| match f {
        Fault::AccountLock => Err(injected("lock file")),
        _ => Ok(()),
    });
    testlog::capture();
    assert_eq!(fetch(&h, &expired()), expired_sentinel());
    assert!(testlog::text().contains("failed unexpectedly"));
}

#[test]
fn unattributed_live_recovers_from_the_slots_backup() {
    let h = setup();
    let foreign = creds("sk-x", "rt-x", 1000);
    set_live(&h, &foreign);
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    let rec = fetch(&h, &foreign);
    assert_eq!(rec.usage, Some(usage()));
    // The backup's grant was the one consumed, never the foreign one.
    assert_eq!(*posted.lock().unwrap(), vec![expired()]);
    assert_eq!(live(&h), refreshed());
    assert_eq!(backup(&h), refreshed());
}

#[test]
fn unattributed_live_with_unusable_backup_never_consumes() {
    let h = setup();
    let foreign = creds("sk-x", "rt-x", 1000);
    set_live(&h, &foreign);
    let posted = h.refresh_returns(ok(&refreshed()));
    testlog::capture();
    assert_eq!(fetch(&h, &foreign), expired_sentinel());
    assert_eq!(fetch(&h, &foreign), expired_sentinel());
    assert!(posted.lock().unwrap().is_empty());
    // Warned once per condition, not per pass.
    let warns = testlog::at(log::Level::Warn);
    assert_eq!(
        warns
            .iter()
            .filter(|m| m.contains("provenance unknown"))
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn live_read_error_defers_instead_of_consuming() {
    let h = setup();
    set_backup(&h, &expired());
    std::fs::create_dir_all(live_path(&h)).unwrap();
    let posted = h.refresh_returns(ok(&refreshed()));
    assert_eq!(fetch(&h, &expired()), expired_sentinel());
    assert!(posted.lock().unwrap().is_empty());
}

#[test]
fn stranded_live_store_is_restored_from_the_backup() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &refreshed());
    let posted = no_post(&h);
    let calls = h.usage_returns(UsageOutcome {
        usage: Some(usage()),
        ..Default::default()
    });
    let rec = fetch(&h, &expired());
    assert_eq!(rec.usage, Some(usage()));
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(live(&h), refreshed());
    assert_eq!(calls.lock().unwrap()[0].1, refreshed());
}

#[test]
fn backup_restore_keeps_the_live_shared_fields() {
    let h = setup();
    let live_with_mcp = pyjson::dumps(&json!({
        "claudeAiOauth": {"accessToken": "sk-active", "refreshToken": "rt-orig", "expiresAt": 1000},
        "mcpOAuth": {"srv": {"accessToken": "mcp-live"}}}));
    set_live(&h, &live_with_mcp);
    set_backup(&h, &refreshed());
    no_post(&h);
    fetch(&h, &live_with_mcp);
    let now: serde_json::Value = serde_json::from_str(&live(&h)).unwrap();
    assert_eq!(now["mcpOAuth"]["srv"]["accessToken"], "mcp-live");
    assert_eq!(now["claudeAiOauth"]["refreshToken"], "rt-new");
}

#[test]
fn expiry_after_unresynced_rotation_defers_without_verified_lineage() {
    let h = setup();
    let newer = creds("sk-2", "rt-2", 2000);
    set_live(&h, &newer);
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    assert_eq!(fetch(&h, &newer), expired_sentinel());
    assert!(posted.lock().unwrap().is_empty());
}

#[test]
fn expiry_after_unresynced_rotation_consumes_live_when_verified() {
    let h = setup();
    let newer = creds("sk-2", "rt-2", 2000);
    set_live(&h, &newer);
    set_backup(&h, &expired());
    h.sw.set_probe_verdict(
        "1",
        EMAIL,
        &oauth::credential_fingerprint(&newer).unwrap(),
        true,
    );
    let posted = h.refresh_returns(ok(&refreshed()));
    fetch(&h, &newer);
    assert_eq!(*posted.lock().unwrap(), vec![newer]);
    assert_eq!(backup(&h), refreshed());
}

#[test]
fn stranded_backup_newer_still_restores_not_consumes_live() {
    let h = setup();
    let newer_backup = creds("sk-b", "rt-b", 9_999_999_999_000);
    set_live(&h, &expired());
    set_backup(&h, &newer_backup);
    h.sw.set_probe_verdict(
        "1",
        EMAIL,
        &oauth::credential_fingerprint(&expired()).unwrap(),
        true,
    );
    let posted = no_post(&h);
    fetch(&h, &expired());
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(live(&h), newer_backup);
}

#[test]
fn locally_valid_but_server_rejected_token_refreshes() {
    let h = setup();
    let valid = creds("sk-valid", "rt-orig", 9_999_999_999_000);
    set_live(&h, &valid);
    set_backup(&h, &valid);
    let posted = h.refresh_returns(ok(&refreshed()));
    let n = Arc::new(AtomicUsize::new(0));
    let count = n.clone();
    h.on_usage(move |_, call| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            return UsageOutcome {
                error: Some("http-401".into()),
                ..Default::default()
            };
        }
        assert_eq!(call.credentials, refreshed());
        UsageOutcome {
            usage: Some(usage()),
            ..Default::default()
        }
    });
    let rec = fetch(&h, &valid);
    assert_eq!(rec.usage, Some(usage()));
    assert_eq!(*posted.lock().unwrap(), vec![valid]);
    assert_eq!(live(&h), refreshed());
}

#[test]
fn server_rejected_token_with_no_recovery_surfaces_the_401() {
    let h = setup();
    let valid = creds("sk-valid", "rt-x", 9_999_999_999_000);
    set_live(&h, &valid);
    h.usage_returns(UsageOutcome {
        error: Some("http-401".into()),
        retry_after_s: Some(30.0),
        ..Default::default()
    });
    let rec = fetch(&h, &valid);
    assert_eq!(rec, FetchRecord::failure("http-401", Some(30.0)));
}

#[test]
fn server_rejected_token_lock_contention_still_surfaces_the_401() {
    let h = setup();
    let valid = creds("sk-valid", "rt-orig", 9_999_999_999_000);
    set_live(&h, &valid);
    set_backup(&h, &valid);
    h.usage_returns(UsageOutcome {
        error: Some("http-401".into()),
        ..Default::default()
    });
    h.inject(|f| match f {
        Fault::AccountLock => Err(Error::ClaudeCodeLockTimeout("held".into())),
        _ => Ok(()),
    });
    assert_eq!(fetch(&h, &valid), FetchRecord::failure("http-401", None));
}

#[test]
fn permanent_refresh_errors_strike_the_consumed_generation() {
    for error in ["invalid_grant", "no_refresh_token"] {
        let h = setup();
        set_live(&h, &expired());
        set_backup(&h, &expired());
        h.refresh_returns(RefreshOutcome::failed(error));
        let rec = fetch(&h, &expired());
        assert_eq!(rec.error.as_deref(), Some(error));
        assert_eq!(rec.struck_fp, oauth::credential_fingerprint(&expired()));
        assert_eq!(live(&h), expired());
    }
}

#[test]
fn an_empty_successful_reply_is_a_dead_lineage() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    h.refresh_returns(RefreshOutcome::default());
    assert_eq!(
        fetch(&h, &expired()).error.as_deref(),
        Some("invalid_grant")
    );
}

#[test]
fn a_rejected_grant_whose_source_moved_is_not_a_strike() {
    let h = setup();
    // The live bytes drifted from the backup within one lineage, so the
    // live copy is what is POSTed and re-read.
    let drifted = creds("sk-drifted", "rt-orig", 1000);
    set_live(&h, &drifted);
    set_backup(&h, &expired());
    let path = live_path(&h);
    h.on_refresh(move |_| {
        // Another writer rotated the live store while our POST was in flight.
        std::fs::write(&path, creds("sk-z", "rt-z", 9_999_999_999_000)).unwrap();
        RefreshOutcome::failed("invalid_grant")
    });
    let rec = fetch(&h, &drifted);
    assert_eq!(rec, FetchRecord::failure("refresh-failed", None));
}

#[test]
fn transient_refresh_failure_backs_off_via_the_store() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    h.refresh_returns(RefreshOutcome::failed("transient"));
    assert_eq!(
        fetch(&h, &expired()),
        FetchRecord::failure("refresh-failed", None)
    );
    assert_eq!(live(&h), expired());
}

#[test]
fn backup_write_failure_still_persists_live_and_never_fails() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    h.refresh_returns(ok(&refreshed()));
    h.inject(|f| match f {
        Fault::WriteAccountCredentials { .. } => Err(injected("disk full")),
        _ => Ok(()),
    });
    let rec = fetch(&h, &expired());
    h.heal();
    assert_eq!(rec.usage, Some(usage()));
    assert_eq!(live(&h), refreshed());
    // The successor is self-attributed, so the next expiry may consume it.
    let fp = oauth::credential_fingerprint(&refreshed()).unwrap();
    assert_eq!(h.sw.probe_verdict("1", EMAIL, &fp), Some(true));
}

#[test]
fn non_expired_fetches_without_refreshing() {
    let h = setup();
    let valid = creds("sk-valid", "rt-orig", 9_999_999_999_000);
    set_live(&h, &valid);
    set_backup(&h, &valid);
    let posted = no_post(&h);
    h.on_profile(|_| panic!("same lineage: no probe"));
    let rec = fetch(&h, &valid);
    assert_eq!(rec.usage, Some(usage()));
    assert!(posted.lock().unwrap().is_empty());
}

#[test]
fn fresh_fetch_resyncs_backup_after_external_rotation() {
    let h = setup();
    let rotated = creds("sk-cc", "rt-cc", 9_999_999_999_000);
    set_live(&h, &rotated);
    set_backup(&h, &expired());
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    h.on_profile(move |_| {
        p.fetch_add(1, Ordering::SeqCst);
        self_profile()
    });
    fetch(&h, &rotated);
    assert_eq!(backup(&h), rotated);
    assert_eq!(probes.load(Ordering::SeqCst), 1);
}

#[test]
fn fresh_foreign_probe_mismatch_skips_resync_warns_once_and_caches() {
    let h = setup();
    let foreign = creds("sk-x", "rt-x", 9_999_999_999_000);
    set_live(&h, &foreign);
    set_backup(&h, &expired());
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    h.on_profile(move |_| {
        p.fetch_add(1, Ordering::SeqCst);
        Some(Identity {
            uuid: "someone-else".into(),
            email: Some("x@example.com".into()),
            organization_uuid: Some(String::new()),
        })
    });
    testlog::capture();
    assert_eq!(
        fetch(&h, &foreign),
        FetchRecord::sentinel(USAGE_FOREIGN_CREDENTIAL)
    );
    assert_eq!(
        fetch(&h, &foreign),
        FetchRecord::sentinel(USAGE_FOREIGN_CREDENTIAL)
    );
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    assert_eq!(backup(&h), expired());
    let warns = testlog::at(log::Level::Warn);
    assert_eq!(
        warns
            .iter()
            .filter(|m| m.contains("different account"))
            .count(),
        1
    );
}

#[test]
fn fresh_probe_failure_skips_resync_and_retries_next_pass() {
    let h = setup();
    let rotated = creds("sk-cc", "rt-cc", 9_999_999_999_000);
    set_live(&h, &rotated);
    set_backup(&h, &expired());
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    h.on_profile(move |_| {
        p.fetch_add(1, Ordering::SeqCst);
        None
    });
    fetch(&h, &rotated);
    fetch(&h, &rotated);
    assert_eq!(probes.load(Ordering::SeqCst), 2);
    assert_eq!(backup(&h), expired());
}

#[test]
fn uuid_less_slot_exact_email_org_match_resyncs_and_backfills() {
    let h = setup();
    let mut data = h.seq();
    data["accounts"]["1"]["uuid"] = json!("");
    data["accounts"]["1"]["organizationUuid"] = json!("");
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    let rotated = creds("sk-cc", "rt-cc", 9_999_999_999_000);
    set_live(&h, &rotated);
    set_backup(&h, &expired());
    h.on_profile(|_| {
        Some(Identity {
            uuid: "uuid-found".into(),
            email: Some(EMAIL.into()),
            organization_uuid: Some(String::new()),
        })
    });
    fetch(&h, &rotated);
    assert_eq!(backup(&h), rotated);
    assert_eq!(h.record("1")["uuid"], "uuid-found");
}

#[test]
fn uuid_less_slot_email_match_with_missing_org_is_unverifiable() {
    let h = setup();
    let mut data = h.seq();
    data["accounts"]["1"]["uuid"] = json!("");
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    let rotated = creds("sk-cc", "rt-cc", 9_999_999_999_000);
    set_live(&h, &rotated);
    set_backup(&h, &expired());
    h.on_profile(|_| {
        Some(Identity {
            uuid: "u".into(),
            email: Some(EMAIL.into()),
            organization_uuid: None,
        })
    });
    let rec = fetch(&h, &rotated);
    assert_eq!(rec.usage, Some(usage()));
    assert_eq!(backup(&h), expired());
    let fp = oauth::credential_fingerprint(&rotated).unwrap();
    assert_eq!(h.sw.probe_verdict("1", EMAIL, &fp), None);
}

#[test]
fn verdict_does_not_survive_a_slot_identity_change() {
    let h = setup();
    let fp = oauth::credential_fingerprint(&refreshed()).unwrap();
    h.sw.set_probe_verdict("1", EMAIL, &fp, true);
    assert_eq!(h.sw.probe_verdict("1", EMAIL, &fp), Some(true));
    let mut data = h.seq();
    data["accounts"]["1"]["uuid"] = json!("uuid-recreated");
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    assert_eq!(h.sw.probe_verdict("1", EMAIL, &fp), None);
}

#[test]
fn degraded_read_never_consumes_nor_resyncs() {
    let h = setup();
    set_live(&h, &expired());
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    let degraded = ActiveCredentials {
        value: Some(expired()),
        keychain_unavailable: false,
        degraded: true,
    };
    h.sw.record_active_verdict(Some(degraded));
    assert_eq!(
        fetch(&h, &expired()),
        FetchRecord::sentinel(USAGE_KEYCHAIN_UNAVAILABLE)
    );
    assert!(posted.lock().unwrap().is_empty());

    let rotated = creds("sk-cc", "rt-cc", 9_999_999_999_000);
    h.on_profile(|_| panic!("a degraded read feeds no resync"));
    let rec = fetch(&h, &rotated);
    assert_eq!(rec.usage, Some(usage()));
    assert_eq!(backup(&h), expired());
    h.sw.record_active_verdict(None);
}

#[test]
fn securestorage_env_refuses_the_active_consume() {
    let h = setup_on(Harness::with_env(Platform::Linux, |e| {
        e.with_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/elsewhere")
    }));
    set_live(&h, &expired());
    set_backup(&h, &expired());
    let posted = h.refresh_returns(ok(&refreshed()));
    assert_eq!(
        fetch(&h, &expired()),
        FetchRecord::failure("store-unmirrored", None)
    );
    assert!(posted.lock().unwrap().is_empty());
}

#[test]
fn no_token_returns_no_credentials() {
    let h = setup();
    assert_eq!(fetch(&h, ""), FetchRecord::sentinel(USAGE_NO_CREDENTIALS));
    assert_eq!(
        fetch(&h, r#"{"claudeAiOauth": {"refreshToken": "rt"}}"#),
        FetchRecord::sentinel(USAGE_NO_CREDENTIALS)
    );
}
