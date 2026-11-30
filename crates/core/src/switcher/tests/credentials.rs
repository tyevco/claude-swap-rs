//! The backup wrappers, session invalidation after a backup write, capture
//! reads, and `test_switcher.py`'s `TestAdoptSessionCredential`.

use serde_json::json;

use crate::Error;
use crate::credentials::{CLAUDE_CODE_KEYCHAIN_SERVICE, keychain_service_name};
use crate::macos_keychain::keychain_account_name;
use crate::session::{is_session_stale, mark_session_stale};
use crate::switcher::testkit::*;
use crate::{Platform, pyjson};

const EMAIL: &str = "test@example.com";

// -- TestAdoptSessionCredential --------------------------------------------

fn adopt_setup(h: &Harness, backup: &str) {
    h.sw.setup_directories().unwrap();
    h.sw.write_account_credentials("2", EMAIL, backup).unwrap();
}

fn seed_profile(h: &Harness, creds: &str, email: &str) -> std::path::PathBuf {
    let dir = h.sw.session_dir("2", EMAIL);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".credentials.json"), creds).unwrap();
    std::fs::write(
        dir.join(".claude.json"),
        pyjson::dumps(
            &json!({"oauthAccount": {"emailAddress": email, "organizationUuid": "org-uuid"}}),
        ),
    )
    .unwrap();
    dir
}

#[test]
fn quiescent_profile_ahead_is_adopted() {
    let h = Harness::new();
    let backup = h.oauth_creds("sk-backup", -3600.0);
    let profile = h.oauth_creds("sk-session", 7200.0);
    adopt_setup(&h, &backup);
    let dir = seed_profile(&h, &profile, EMAIL);
    assert_eq!(
        h.sw.adopt_session_credential("2", EMAIL, "org-uuid")
            .unwrap(),
        Some(true)
    );
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), profile);
    assert_eq!(
        std::fs::read_to_string(dir.join(".credentials.json")).unwrap(),
        profile
    );
}

#[test]
fn live_profile_is_not_adopted() {
    let h = Harness::new();
    let backup = h.oauth_creds("sk-backup", -3600.0);
    adopt_setup(&h, &backup);
    let dir = seed_profile(&h, &h.oauth_creds("sk-session", 7200.0), EMAIL);
    let records = dir.join("sessions");
    std::fs::create_dir_all(&records).unwrap();
    let pid = std::process::id();
    std::fs::write(
        records.join(format!("{pid}.json")),
        format!("{{\"pid\": {pid}}}"),
    )
    .unwrap();
    assert_eq!(
        h.sw.adopt_session_credential("2", EMAIL, "org-uuid")
            .unwrap(),
        None
    );
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), backup);
}

#[test]
fn stale_marked_profile_is_not_adopted() {
    let h = Harness::new();
    let backup = h.oauth_creds("sk-backup", -3600.0);
    adopt_setup(&h, &backup);
    let dir = seed_profile(&h, &h.oauth_creds("sk-session", 7200.0), EMAIL);
    assert!(mark_session_stale(&h.env, &dir));
    assert_eq!(
        h.sw.adopt_session_credential("2", EMAIL, "org-uuid")
            .unwrap(),
        Some(false)
    );
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), backup);
}

#[test]
fn profile_behind_a_relogin_or_on_the_same_generation_is_not_adopted() {
    let h = Harness::new();
    let backup = h.oauth_creds("sk-backup", 7200.0);
    adopt_setup(&h, &backup);
    seed_profile(&h, &h.oauth_creds("sk-session", -60.0), EMAIL);
    assert_eq!(
        h.sw.adopt_session_credential("2", EMAIL, "org-uuid")
            .unwrap(),
        Some(false)
    );
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), backup);

    let same = Harness::new();
    let creds = same.oauth_creds("sk-same", 7200.0);
    adopt_setup(&same, &creds);
    seed_profile(&same, &creds, EMAIL);
    assert_eq!(
        same.sw
            .adopt_session_credential("2", EMAIL, "org-uuid")
            .unwrap(),
        Some(false)
    );
}

#[test]
fn profile_logged_in_as_another_account_is_not_adopted() {
    let h = Harness::new();
    let backup = h.oauth_creds("sk-backup", -3600.0);
    adopt_setup(&h, &backup);
    seed_profile(
        &h,
        &h.oauth_creds("sk-session", 7200.0),
        "other@example.com",
    );
    assert_eq!(
        h.sw.adopt_session_credential("2", EMAIL, "org-uuid")
            .unwrap(),
        Some(false)
    );
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), backup);
}

#[test]
fn unreadable_session_record_is_undecidable() {
    let h = Harness::new();
    let backup = h.oauth_creds("sk-backup", -3600.0);
    adopt_setup(&h, &backup);
    let dir = seed_profile(&h, &h.oauth_creds("sk-session", 7200.0), EMAIL);
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(dir.join("sessions").join("9999.json"), "not json{{{").unwrap();
    assert_eq!(
        h.sw.adopt_session_credential("2", EMAIL, "org-uuid")
            .unwrap(),
        None
    );
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), backup);
}

#[test]
fn profile_with_an_unreadable_identity_is_not_adopted() {
    for broken in ["corrupt", "missing", "no-email"] {
        let h = Harness::new();
        let backup = h.oauth_creds("sk-backup", -3600.0);
        adopt_setup(&h, &backup);
        let dir = seed_profile(&h, &h.oauth_creds("sk-session", 7200.0), EMAIL);
        let identity = dir.join(".claude.json");
        match broken {
            "corrupt" => std::fs::write(&identity, "not json{{{").unwrap(),
            "missing" => std::fs::remove_file(&identity).unwrap(),
            _ => std::fs::write(&identity, r#"{"oauthAccount": {}}"#).unwrap(),
        }
        assert_eq!(
            h.sw.adopt_session_credential("2", EMAIL, "org-uuid")
                .unwrap(),
            None,
            "{broken}"
        );
        assert_eq!(h.sw.read_account_credentials("2", EMAIL), backup);
    }
}

#[test]
fn same_generation_with_an_unreadable_identity_is_not_ahead() {
    let h = Harness::new();
    let creds = h.oauth_creds("sk-same", 7200.0);
    adopt_setup(&h, &creds);
    let dir = seed_profile(&h, &creds, EMAIL);
    std::fs::remove_file(dir.join(".claude.json")).unwrap();
    assert_eq!(
        h.sw.adopt_session_credential("2", EMAIL, "org-uuid")
            .unwrap(),
        Some(false)
    );
}

// -- _post_backup_write ----------------------------------------------------

#[test]
fn a_backup_write_invalidates_a_quiescent_profile_but_keeps_its_history() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let dir = h.sw.session_dir("2", EMAIL);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".credentials.json"), "old").unwrap();
    std::fs::write(dir.join("history.jsonl"), "kept").unwrap();
    assert!(mark_session_stale(&h.env, &dir));
    h.sw.write_account_credentials("2", EMAIL, "new").unwrap();
    assert!(!dir.join(".credentials.json").exists());
    assert!(dir.join("history.jsonl").exists());
    assert!(!is_session_stale(&dir));
}

#[test]
fn a_backup_write_marks_a_live_profile_stale_and_leaves_its_credential() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let dir = h.sw.session_dir("2", EMAIL);
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(dir.join(".credentials.json"), "live").unwrap();
    let pid = std::process::id();
    std::fs::write(
        dir.join("sessions").join(format!("{pid}.json")),
        format!("{{\"pid\": {pid}}}"),
    )
    .unwrap();
    h.sw.write_account_credentials("2", EMAIL, "new").unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join(".credentials.json")).unwrap(),
        "live"
    );
    assert!(is_session_stale(&dir));
}

#[test]
fn persist_backup_credentials_takes_the_lock() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    h.sw.persist_backup_credentials("3", "c@x.io", "rotated")
        .unwrap();
    assert_eq!(h.sw.read_account_credentials("3", "c@x.io"), "rotated");
}

#[test]
fn delete_account_files_removes_backups_and_profile() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    h.sw.write_account_credentials("4", EMAIL, "c").unwrap();
    h.sw.write_account_config("4", EMAIL, "{}").unwrap();
    let dir = h.sw.session_dir("4", EMAIL);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(mark_session_stale(&h.env, &dir));
    h.sw.delete_account_files("4", EMAIL).unwrap();
    assert_eq!(h.sw.read_account_credentials("4", EMAIL), "");
    assert_eq!(h.sw.read_account_config("4", EMAIL).unwrap(), "");
    assert!(!dir.exists());
    assert!(!is_session_stale(&dir));
}

#[test]
fn prune_mappings_drops_the_identity_and_says_so() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let store = crate::mappings::MappingStore::new(h.env.clone(), &h.sw.backup_dir);
    let project = h.home.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    store.set(&project, EMAIL, "").unwrap();
    h.sw.prune_mappings(EMAIL, "").unwrap();
    assert!(store.all().is_empty());
    assert!(
        h.stdout()
            .contains("Removed 1 directory mapping(s) for this account")
    );
    h.sw.prune_mappings(EMAIL, "").unwrap();
    assert_eq!(h.stdout(), "");
}

// -- _prepare_credentials_for_activation -----------------------------------

#[test]
fn activation_takes_shared_fields_from_the_live_credential() {
    let h = Harness::new();
    let target = r#"{"claudeAiOauth": {"accessToken": "t"}, "mcpOAuth": {"old": 1}, "trustedDeviceToken": "td"}"#;
    let live = r#"{"claudeAiOauth": {"accessToken": "l"}, "mcpOAuth": {"new": 2}}"#;
    let composed: serde_json::Value =
        serde_json::from_str(&h.sw.prepare_credentials_for_activation(target, Some(live))).unwrap();
    assert_eq!(composed["mcpOAuth"], json!({"new": 2}));
    assert_eq!(composed["trustedDeviceToken"], "td");
    assert_eq!(composed["claudeAiOauth"]["accessToken"], "t");
    assert_eq!(
        h.sw.prepare_credentials_for_activation(target, None),
        target
    );
}

// -- _read_capture_credentials ---------------------------------------------

#[test]
fn capture_reads_the_active_store_by_default() {
    let h = Harness::new();
    h.mock_credentials_file();
    let creds = h.sw.read_capture_credentials().unwrap().unwrap();
    assert!(creds.contains("test-token"));
}

#[test]
fn capture_follows_claude_config_dir_and_its_own_api_key() {
    let h = Harness::with_env(Platform::Linux, |env| {
        let profile = env.home.join("profile");
        env.with_var("CLAUDE_CONFIG_DIR", profile.as_os_str())
    });
    let profile = h.home.join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    // Nothing there: the profile's own primaryApiKey, else "".
    assert_eq!(
        h.sw.read_capture_credentials().unwrap().as_deref(),
        Some("")
    );
    std::fs::write(
        profile.join(".claude.json"),
        r#"{"primaryApiKey": "sk-ant-api03-x"}"#,
    )
    .unwrap();
    assert_eq!(
        h.sw.read_capture_credentials().unwrap().as_deref(),
        Some("sk-ant-api03-x")
    );
    std::fs::write(profile.join(".credentials.json"), "profile-creds").unwrap();
    assert_eq!(
        h.sw.read_capture_credentials().unwrap().as_deref(),
        Some("profile-creds")
    );
}

#[test]
fn capture_with_empty_secure_storage_reads_the_unsuffixed_item() {
    let h = Harness::with_env(Platform::MacOs, |env| {
        env.with_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", "")
    });
    let account = keychain_account_name(&h.env);
    h.env
        .keychain
        .set(CLAUDE_CODE_KEYCHAIN_SERVICE, &account, "default-item")
        .unwrap();
    assert_eq!(
        h.sw.read_capture_credentials().unwrap().as_deref(),
        Some("default-item")
    );
}

#[test]
fn capture_from_a_locked_profile_keychain_refuses() {
    let h = Harness::with_env(Platform::MacOs, |env| {
        let profile = env.home.join("profile");
        env.with_var("CLAUDE_CONFIG_DIR", profile.as_os_str())
    });
    let profile = h.home.join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(".credentials.json"), "maybe-stale-seed").unwrap();
    let service = keychain_service_name(&profile.to_string_lossy());
    h.env
        .keychain
        .set(&service, &keychain_account_name(&h.env), "rotated")
        .unwrap();
    assert_eq!(
        h.sw.read_capture_credentials().unwrap().as_deref(),
        Some("rotated")
    );
    h.keychain.lock(true);
    assert!(matches!(
        h.sw.read_capture_credentials(),
        Err(Error::CredentialRead(_))
    ));
}
