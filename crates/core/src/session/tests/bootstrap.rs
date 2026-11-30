//! `TestBootstrap`, `TestIsSessionValid`, `TestBootstrapRefreshRoutesThroughGate`,
//! `TestAConsumedGrantIsNotSpentOnAProfileThatWonBootstrap`.

use std::sync::Arc;

use serde_json::{Value, json};

use super::kit::*;
use crate::credentials::services::keychain_service_name;
use crate::macos_keychain::keychain_account_name;
use crate::oauth::RefreshOutcome;
use crate::session::{STALE_MARKER, is_session_stale, mark_session_stale};
use crate::{Error, Platform};

fn keychain_item(s: &S) -> (String, String) {
    (
        keychain_service_name(&s.session_dir().to_string_lossy()),
        keychain_account_name(&s.h.env),
    )
}

fn mark_stale(dir: &std::path::Path, legacy: bool, s: &S) {
    if legacy {
        write(dir.join(STALE_MARKER), "");
    } else {
        assert!(mark_session_stale(&s.h.env, dir));
    }
}

#[test]
fn happy_path() {
    let s = S::new();
    let m = s.mgr();
    refresh_rotates(&m);
    let (dir, num, email) = m.setup_session("2", false, None).unwrap();
    assert_eq!((num.as_str(), email.as_str()), (ACCOUNT_NUM, ACCOUNT_EMAIL));
    assert_eq!(read(dir.join(".credentials.json")), rotated_creds());
    let config = json_of(dir.join(".claude.json"));
    assert_eq!(config["oauthAccount"]["emailAddress"], ACCOUNT_EMAIL);
    assert_eq!(config["hasCompletedOnboarding"], true);
    assert_eq!(
        config["theme"], "light",
        "carried over from the backup config"
    );
    assert_eq!(
        s.sw().read_account_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL),
        rotated_creds()
    );
    assert!(
        s.probes().iter().all(|p| p == &dir.to_string_lossy()),
        "the probe points at the profile"
    );
}

#[cfg(unix)]
#[test]
fn profile_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let s = S::new();
    let m = s.mgr();
    refresh_rotates(&m);
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    let mode = |p: std::path::PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(dir.clone()), 0o700);
    assert_eq!(mode(dir.join(".credentials.json")), 0o600);
    assert_eq!(mode(dir.join(".claude.json")), 0o600);
}

#[test]
fn reuse_skips_refresh_and_writes() {
    let s = S::new();
    let m = s.mgr();
    let calls = refresh_rotates(&m);
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    let first = read(dir.join(".credentials.json"));
    let after_bootstrap = calls.lock().unwrap().len();
    let (dir2, _, _) = m.setup_session("2", false, None).unwrap();
    assert_eq!(dir2, dir);
    assert_eq!(
        calls.lock().unwrap().len(),
        after_bootstrap,
        "no new refresh"
    );
    assert_eq!(read(dir.join(".credentials.json")), first);
}

#[test]
fn refresh_failure_uses_stored_creds() {
    let s = S::new();
    let m = s.mgr();
    gate_returns(&m, RefreshOutcome::failed("transient"));
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    assert_eq!(read(dir.join(".credentials.json")), creds());
    assert!(s.stdout().contains("Could not refresh"));
}

#[test]
fn a_session_is_not_seeded_from_the_live_login() {
    // The live login holds this account's refresh token (#590): the real gate
    // leaves that grant to Claude Code, and the launch must refuse.
    let s = S::new();
    s.sw().write_credentials(&creds()).unwrap();
    let posted = s.h.refresh_returns(RefreshOutcome::failed("transient"));
    let m = s.mgr();
    let err = m.setup_session("2", false, None).unwrap_err();
    assert!(err.to_string().contains("live login"), "{err}");
    assert!(posted.lock().unwrap().is_empty());
    assert!(!s.session_dir().join(".credentials.json").exists());
}

#[test]
fn bootstrap_checks_the_login_it_copies() {
    // The gate reports success without its live-login check when the backup
    // moved after the caller's snapshot; the copy must still be refused before
    // anything of the profile is touched.
    let s = S::new();
    let fresh = crate::pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "fresh-access", "refreshToken": "shared-refresh",
        "expiresAt": 9_999_999_999_999_i64}}));
    s.sw()
        .write_account_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL, &fresh)
        .unwrap();
    s.sw().write_credentials(&fresh).unwrap();
    let (service, account) = keychain_item(&s);
    s.h.env.keychain.set(&service, &account, "kept").unwrap();
    let m = s.mgr();
    gate_returns(
        &m,
        RefreshOutcome {
            credentials: Some(fresh.clone()),
            ..Default::default()
        },
    );
    let err = m.setup_session("2", false, None).unwrap_err();
    assert!(err.to_string().contains("live login"), "{err}");
    assert_eq!(
        s.h.env.keychain.get(&service, &account).unwrap().as_deref(),
        Some("kept"),
        "nothing of the profile was touched"
    );
    assert!(!s.session_dir().join(".credentials.json").exists());
}

#[test]
fn setup_token_account_skips_refresh_silently() {
    let s = S::new();
    let token = crate::pyjson::dumps(
        &json!({"claudeAiOauth": {"accessToken": "sk-ant-oat01-x", "expiresAt": 0}}),
    );
    s.sw()
        .write_account_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL, &token)
        .unwrap();
    let m = s.mgr();
    let calls = gate_returns(&m, RefreshOutcome::failed("transient"));
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    assert!(calls.lock().unwrap().is_empty());
    assert!(!s.stdout().contains("Could not refresh"));
    assert_eq!(read(dir.join(".credentials.json")), token);
}

#[test]
fn missing_credentials() {
    let s = S::new();
    s.sw()
        .delete_account_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL);
    let err = s.mgr().setup_session("2", false, None).unwrap_err();
    assert!(err.to_string().contains("no stored credentials"), "{err}");
}

#[test]
fn missing_config() {
    let s = S::new();
    std::fs::remove_file(s.sw().config_backup_path(ACCOUNT_NUM, ACCOUNT_EMAIL)).unwrap();
    let m = s.mgr();
    refresh_rotates(&m);
    let err = m.setup_session("2", false, None).unwrap_err();
    assert!(err.to_string().contains("no stored config backup"), "{err}");
}

#[test]
fn validation_failure_cleans_up() {
    let s = S::new();
    s.auth("invalid");
    let (service, account) = keychain_item(&s);
    s.h.env.keychain.set(&service, &account, "stale").unwrap();
    let m = s.mgr();
    refresh_rotates(&m);
    let err = m.setup_session("2", false, None).unwrap_err();
    assert!(matches!(err, Error::Session(_)));
    assert!(err.to_string().contains("failed validation"), "{err}");
    assert!(!s.session_dir().exists());
    assert_eq!(s.h.env.keychain.get(&service, &account).unwrap(), None);
}

#[test]
fn stale_keychain_entry_deleted_before_seed() {
    let s = S::new();
    let (service, account) = keychain_item(&s);
    s.h.env.keychain.set(&service, &account, "stale").unwrap();
    let m = s.mgr();
    refresh_rotates(&m);
    m.setup_session("2", false, None).unwrap();
    assert_eq!(s.h.env.keychain.get(&service, &account).unwrap(), None);
}

#[test]
fn stale_marker_forces_rebootstrap_after_session_exits() {
    for legacy in [false, true] {
        let s = S::new();
        let m = s.mgr();
        refresh_rotates(&m);
        let (dir, _, _) = m.setup_session("2", false, None).unwrap();
        write(dir.join(".credentials.json"), "stale lineage");
        mark_stale(&dir, legacy, &s);
        m.setup_session("2", false, None).unwrap();
        assert_eq!(read(dir.join(".credentials.json")), rotated_creds());
        assert!(!is_session_stale(&dir), "legacy={legacy}");
    }
}

#[test]
fn stale_marker_plus_probe_timeout_still_rebootstraps() {
    // The stale path deletes .credentials.json before re-validating; a timeout
    // there must not lean valid, and the post-bootstrap timeout must not
    // delete the freshly seeded profile.
    let s = S::new();
    let m = s.mgr();
    refresh_rotates(&m);
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    write(dir.join(STALE_MARKER), "");
    s.auth("timeout");
    m.setup_session("2", false, None).unwrap();
    assert_eq!(read(dir.join(".credentials.json")), rotated_creds());
    assert!(!dir.join(STALE_MARKER).exists());
}

#[test]
fn stale_marker_preserved_while_session_still_live() {
    for legacy in [false, true] {
        let s = S::new();
        let m = s.mgr();
        refresh_rotates(&m);
        let (dir, _, _) = m.setup_session("2", false, None).unwrap();
        write(dir.join(".credentials.json"), "live lineage");
        mark_stale(&dir, legacy, &s);
        make_live(&dir);
        m.setup_session("2", false, None).unwrap();
        assert_eq!(read(dir.join(".credentials.json")), "live lineage");
        assert!(is_session_stale(&dir), "legacy={legacy}");
    }
}

#[test]
fn rebootstrap_preserves_profile_history() {
    let s = S::new();
    let m = s.mgr();
    refresh_rotates(&m);
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    let mut config = json_of(dir.join(".claude.json"));
    config["projects"] = json!({"/some/project": {"history": ["x"]}});
    write(dir.join(".claude.json"), &crate::pyjson::dumps(&config));
    std::fs::remove_file(dir.join(".credentials.json")).unwrap();
    m.setup_session("2", false, None).unwrap();
    let merged = json_of(dir.join(".claude.json"));
    assert_eq!(
        merged["projects"],
        json!({"/some/project": {"history": ["x"]}})
    );
    assert_eq!(merged["oauthAccount"]["emailAddress"], ACCOUNT_EMAIL);
}

#[test]
fn theme_defaults_to_dark_and_an_existing_theme_is_kept() {
    let s = S::new();
    s.sw()
        .write_account_config(
            ACCOUNT_NUM,
            ACCOUNT_EMAIL,
            &crate::pyjson::dumps(&json!({"oauthAccount": {"emailAddress": ACCOUNT_EMAIL}})),
        )
        .unwrap();
    let m = s.mgr();
    refresh_rotates(&m);
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    assert_eq!(json_of(dir.join(".claude.json"))["theme"], "dark");
}

// -- TestIsSessionValid ------------------------------------------------------

fn valid_payload() -> Value {
    json!({"loggedIn": true, "authMethod": "claude.ai", "email": ACCOUNT_EMAIL, "orgId": ORG_UUID})
}

fn check(payload: Value, rc: i32) -> bool {
    let s = S::new();
    let dir = s.h.tmp.path().join("probe-dir");
    std::fs::create_dir_all(&dir).unwrap();
    s.auth_payload(&payload, rc);
    s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID)
}

#[test]
fn validity_verdicts() {
    assert!(check(valid_payload(), 0));
    let mut p = valid_payload();
    p["authMethod"] = json!("apiKey");
    assert!(!check(p, 0), "API-key auth");
    let mut p = valid_payload();
    p["email"] = json!("other@example.com");
    assert!(!check(p, 0), "wrong email");
    let mut p = valid_payload();
    p["orgId"] = json!("different-org");
    assert!(!check(p, 0), "wrong org");
    let mut p = valid_payload();
    p.as_object_mut().unwrap().remove("orgId");
    assert!(check(p, 0), "lenient when the org is absent");
    assert!(!check(valid_payload(), 1), "nonzero exit");
    let mut p = valid_payload();
    p["loggedIn"] = json!("yes");
    assert!(!check(p, 0), "loggedIn must be true itself");
}

#[test]
fn rejects_missing_dir() {
    let s = S::new();
    assert!(
        !s.mgr()
            .is_session_valid(&s.h.tmp.path().join("missing"), ACCOUNT_EMAIL, ORG_UUID)
    );
}

/// Local artifacts of a bootstrapped profile, with the probe timing out.
fn timed_out_profile(email: &str) -> (S, std::path::PathBuf) {
    let s = S::new();
    let dir = s.h.tmp.path().join("probe-dir");
    write(dir.join(".credentials.json"), "{}");
    write(
        dir.join(".claude.json"),
        &crate::pyjson::dumps(
            &json!({"oauthAccount": {"emailAddress": email, "organizationUuid": ORG_UUID}}),
        ),
    );
    s.auth("timeout");
    (s, dir)
}

#[test]
fn probe_timeout_leans_valid() {
    let (s, dir) = timed_out_profile(ACCOUNT_EMAIL);
    assert!(s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID));
}

#[test]
fn probe_timeout_needs_credential_material() {
    let (s, dir) = timed_out_profile(ACCOUNT_EMAIL);
    std::fs::remove_file(dir.join(".credentials.json")).unwrap();
    assert!(!s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID));
}

#[test]
fn probe_timeout_accepts_keychain_only_credentials() {
    let (s, dir) = timed_out_profile(ACCOUNT_EMAIL);
    std::fs::remove_file(dir.join(".credentials.json")).unwrap();
    s.h.env
        .keychain
        .set(
            &keychain_service_name(&dir.to_string_lossy()),
            &keychain_account_name(&s.h.env),
            "migrated material",
        )
        .unwrap();
    assert!(s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID));
}

#[test]
fn probe_timeout_with_unreadable_keychain_leans_valid() {
    let (s, dir) = timed_out_profile(ACCOUNT_EMAIL);
    std::fs::remove_file(dir.join(".credentials.json")).unwrap();
    s.h.keychain.lock(true);
    assert!(s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID));
}

#[test]
fn probe_timeout_rejects_empty_credential_file() {
    let (s, dir) = timed_out_profile(ACCOUNT_EMAIL);
    write(dir.join(".credentials.json"), "");
    assert!(!s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID));
}

#[test]
fn probe_timeout_still_rejects_drifted_identity() {
    let (s, dir) = timed_out_profile("other@example.com");
    assert!(!s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID));
}

#[test]
fn probe_timeout_lenient_on_unreadable_identity() {
    let (s, dir) = timed_out_profile(ACCOUNT_EMAIL);
    write(dir.join(".claude.json"), "not json");
    assert!(s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID));
}

#[test]
fn probe_that_cannot_spawn_stays_invalid() {
    let s = S::with(Platform::MacOs, |e| e.with_var("PATH", "/nonexistent-bin"));
    let dir = s.h.tmp.path().join("probe-dir");
    write(dir.join(".credentials.json"), "{}");
    assert!(!s.mgr().is_session_valid(&dir, ACCOUNT_EMAIL, ORG_UUID));
}

// -- TestBootstrapRefreshRoutesThroughGate -----------------------------------

#[test]
fn bootstrap_uses_the_gate() {
    let s = S::new();
    let posted = s.h.refresh_returns(RefreshOutcome::failed("transient"));
    let m = s.mgr();
    let calls = gate_returns(
        &m,
        RefreshOutcome {
            credentials: Some(rotated_creds()),
            ..Default::default()
        },
    );
    let _ = m.setup_session("2", false, None);
    assert_eq!(calls.lock().unwrap().as_slice(), [creds()]);
    assert!(posted.lock().unwrap().is_empty(), "no direct POST");
}

// -- TestAConsumedGrantIsNotSpentOnAProfileThatWonBootstrap ------------------

/// The pre-lock check misses; a peer then bootstraps (from the pre-rotation
/// backup) while we wait, so the under-lock check hits.
fn peer_bootstraps_while_we_wait(m: &crate::session::SessionManager<'_>) {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    *m.hooks.valid.borrow_mut() = Some(Arc::new(move |dir: &std::path::Path| {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            return Some(false);
        }
        write(dir.join(".credentials.json"), &creds());
        Some(true)
    }));
}

#[test]
fn the_early_return_leaves_the_profile_on_the_rotated_generation() {
    let s = S::new();
    let m = s.mgr();
    refresh_rotates(&m);
    peer_bootstraps_while_we_wait(&m);
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    assert_eq!(
        read(dir.join(".credentials.json")),
        rotated_creds(),
        "the profile kept a generation the consume already spent"
    );
}

#[test]
fn a_live_peer_is_not_re_seeded_beneath_itself() {
    let s = S::new();
    let m = s.mgr();
    refresh_rotates(&m);
    peer_bootstraps_while_we_wait(&m);
    scans(&m, vec![blocker(4242, "", "/tmp", 0)], 0);
    let (dir, _, _) = m.setup_session("2", false, None).unwrap();
    assert_eq!(read(dir.join(".credentials.json")), creds());
}

#[test]
fn an_unverifiable_probe_does_not_destroy_the_profile() {
    let s = S::with(Platform::MacOs, |e| e.with_var("PATH", "/nonexistent-bin"));
    let m = s.mgr();
    refresh_rotates(&m);
    let err = m.setup_session(ACCOUNT_NUM, false, None).unwrap_err();
    assert!(err.to_string().contains("could not be verified"), "{err}");
    assert!(s.session_dir().exists());
}

#[test]
fn a_genuinely_invalid_profile_is_still_cleaned_up() {
    let s = S::new();
    s.auth_payload(&json!({"loggedIn": false}), 0);
    let m = s.mgr();
    refresh_rotates(&m);
    let err = m.setup_session(ACCOUNT_NUM, false, None).unwrap_err();
    assert!(err.to_string().contains("failed validation"), "{err}");
    assert!(!s.session_dir().exists());
}

#[test]
fn a_failed_persist_does_not_seed_the_profile_from_a_spent_grant() {
    let s = S::new();
    std::fs::create_dir_all(s.session_dir()).unwrap();
    let m = s.mgr();
    gate_returns(
        &m,
        RefreshOutcome {
            credentials: Some(rotated_creds()),
            error: Some("transient".into()),
            stashed: true,
            ..Default::default()
        },
    );
    let err = m.setup_session("2", false, None).unwrap_err();
    assert!(err.to_string().contains("stashed — please retry"), "{err}");
    assert_eq!(
        s.sw().read_account_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL),
        creds()
    );
    let seeded = s.session_dir().join(".credentials.json");
    assert!(!seeded.exists() || read(&seeded) != creds());
}

#[test]
fn an_unpersisted_successor_is_not_reported_as_stashed() {
    let s = S::new();
    std::fs::create_dir_all(s.session_dir()).unwrap();
    let m = s.mgr();
    gate_returns(
        &m,
        RefreshOutcome {
            credentials: Some(rotated_creds()),
            error: Some("transient".into()),
            stashed: false,
            ..Default::default()
        },
    );
    let msg = m.setup_session("2", false, None).unwrap_err().to_string();
    assert!(msg.contains("neither be stored nor stashed"));
    assert!(msg.contains("Fix the storage failure"));
    assert!(!msg.contains("the successor is stashed"));
}

#[test]
fn api_key_accounts_are_refused() {
    let s = S::new();
    let mut data = s.h.seq();
    data["accounts"]["2"]["kind"] = json!("api_key");
    s.h.sw.write_json(&s.h.sw.sequence_file, &data).unwrap();
    let err = s.mgr().setup_session("2", false, None).unwrap_err();
    assert!(err.to_string().contains("API-key account"), "{err}");
}
