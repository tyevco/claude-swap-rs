//! Ports `tests/test_move_accounts.py`. The `SpyLock` tests have no
//! counterpart (the lock is not injectable).

use serde_json::json;

use crate::Error;
use crate::credentials::{SECURITY_SERVICE, keychain_service_name};
use crate::keychain::Keychain;
use crate::macos_keychain::keychain_account_name;
use crate::switcher::Fault;
use crate::switcher::testkit::*;
use crate::{Platform, pyjson};

fn sample() -> Harness {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    h
}

fn has_slot(h: &Harness, num: &str) -> bool {
    h.seq()["accounts"].as_object().unwrap().contains_key(num)
}

#[test]
fn move_to_empty_slot_relocates() {
    let h = sample();
    assert_eq!(
        h.sw.move_account("2", "5").unwrap(),
        ("2".into(), "5".into(), false)
    );
    assert_eq!(h.record("5")["email"], "account2@example.com");
    assert!(!has_slot(&h, "2"));
    assert_eq!(h.record("1")["email"], "account1@example.com");
    assert_eq!(h.seq()["sequence"], json!([1, 5]));
}

#[test]
fn move_keeps_sequence_sorted() {
    let h = sample();
    h.sw.move_account("1", "5").unwrap();
    assert_eq!(h.seq()["sequence"], json!([2, 5]));
}

#[test]
fn relocate_rechecks_the_target() {
    let h = sample();
    let err = h.sw.relocate_locked("1", "2").unwrap_err();
    assert!(matches!(&err, Error::Validation(m) if m.contains("already occupied")));
}

#[test]
fn move_unbacked_account_clears_stale_target_key() {
    let h = sample();
    h.sw.write_account_credentials("5", "account2@example.com", "stale-foreign")
        .unwrap();
    h.sw.move_account("2", "5").unwrap();
    assert_eq!(
        h.sw.read_account_credentials("5", "account2@example.com"),
        ""
    );
    assert_eq!(h.record("5")["email"], "account2@example.com");
}

#[test]
fn move_failed_required_clear_aborts_commit() {
    let h = sample();
    h.sw.write_account_credentials("5", "account2@example.com", "stale-foreign")
        .unwrap();
    h.inject(|at| match at {
        Fault::DeleteAccountCredentialsStrict {
            account_num: "5", ..
        } => Err(Error::Credential(
            "Could not clear stored credentials for slot 5 — aborting before commit".into(),
        )),
        _ => Ok(()),
    });
    let err = h.sw.move_account("2", "5").unwrap_err();
    assert!(matches!(&err, Error::Credential(m) if m.contains("aborting before commit")));
    h.heal();
    assert_eq!(h.record("2")["email"], "account2@example.com");
    assert!(!has_slot(&h, "5"));
}

#[cfg(unix)]
#[test]
fn move_strict_clear_fails_closed_on_an_unreadable_dir() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let h = sample();
    h.sw.write_account_credentials("5", "account2@example.com", "stale-foreign")
        .unwrap();
    let dir = &h.sw.credentials_dir;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = h.sw.move_account("2", "5");
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(&result, Err(Error::Config(m)) if m.contains("could not be read")),
        "{result:?}"
    );
    assert_eq!(h.record("2")["email"], "account2@example.com");
    assert!(!has_slot(&h, "5"));
    assert_eq!(
        h.sw.read_account_credentials("5", "account2@example.com"),
        "stale-foreign"
    );
}

#[test]
fn move_fails_closed_on_a_locked_keychain() {
    let h = Harness::on(Platform::MacOs);
    h.write_sequence(&sample_sequence_data());
    let stale = "account-5-account2@example.com";
    h.keychain
        .inner
        .set(SECURITY_SERVICE, stale, "stale-keychain")
        .unwrap();
    h.keychain.lock(true);
    let result = h.sw.move_account("2", "5");
    h.keychain.lock(false);
    assert!(
        matches!(&result, Err(Error::Config(m)) if m.contains("could not be read")),
        "{result:?}"
    );
    assert_eq!(h.record("2")["email"], "account2@example.com");
    assert!(!has_slot(&h, "5"));
    assert_eq!(
        h.keychain
            .inner
            .get(SECURITY_SERVICE, stale)
            .unwrap()
            .as_deref(),
        Some("stale-keychain")
    );
}

#[test]
fn move_metadata_failure_leaves_account_intact() {
    let h = sample();
    h.sw.write_account_credentials("2", "account2@example.com", "creds-two")
        .unwrap();
    let seq_file = h.sw.sequence_file.clone();
    h.inject(move |at| match at {
        Fault::WriteJson { path } if path == seq_file => Err(injected("disk full")),
        _ => Ok(()),
    });
    assert!(matches!(h.sw.move_account("2", "5"), Err(Error::Io(_))));
    h.heal();
    assert_eq!(
        h.sw.read_account_credentials("2", "account2@example.com"),
        "creds-two"
    );
    assert_eq!(
        h.sw.read_account_credentials("5", "account2@example.com"),
        ""
    );
    assert_eq!(h.record("2")["email"], "account2@example.com");
    assert!(!has_slot(&h, "5"));
}

#[test]
fn move_active_account_follows_active() {
    let h = sample();
    h.sw.move_account("1", "9").unwrap();
    assert_eq!(h.seq()["activeAccountNumber"], json!(9));
    assert_eq!(h.record("9")["email"], "account1@example.com");
}

#[test]
fn move_by_alias_carries_the_alias() {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["2"]["alias"] = json!("dev");
    h.write_sequence(&data);
    assert_eq!(
        h.sw.move_account("dev", "7").unwrap(),
        ("2".into(), "7".into(), false)
    );
    assert_eq!(h.record("7")["alias"], "dev");
    assert!(!has_slot(&h, "2"));
}

#[test]
fn move_relocates_backups_and_session_profile() {
    let h = sample();
    h.sw.write_account_credentials("2", "account2@example.com", "creds-two")
        .unwrap();
    h.sw.write_account_config("2", "account2@example.com", "config-two")
        .unwrap();
    let session = h.sw.session_dir("2", "account2@example.com");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("marker.txt"), "history-of-account-two").unwrap();
    h.sw.move_account("2", "5").unwrap();
    let s = &h.sw;
    assert_eq!(
        s.read_account_credentials("5", "account2@example.com"),
        "creds-two"
    );
    assert_eq!(
        s.read_account_config("5", "account2@example.com").unwrap(),
        "config-two"
    );
    assert_eq!(s.read_account_credentials("2", "account2@example.com"), "");
    assert_eq!(
        s.read_account_config("2", "account2@example.com").unwrap(),
        ""
    );
    let moved = s.session_dir("5", "account2@example.com");
    assert_eq!(
        std::fs::read_to_string(moved.join("marker.txt")).unwrap(),
        "history-of-account-two"
    );
    assert!(!session.exists());
}

#[test]
fn move_to_empty_slot_with_missing_backups() {
    let h = sample();
    h.sw.move_account("2", "5").unwrap();
    assert_eq!(h.record("5")["email"], "account2@example.com");
    assert_eq!(
        h.sw.read_account_credentials("5", "account2@example.com"),
        ""
    );
}

#[test]
fn move_to_occupied_slot_swaps_like_swap() {
    let moved = sample();
    assert_eq!(
        moved.sw.move_account("1", "2").unwrap(),
        ("1".into(), "2".into(), true)
    );
    let swapped = sample();
    swapped.sw.swap_accounts("1", "2").unwrap();
    for n in ["1", "2"] {
        assert_eq!(moved.record(n)["email"], swapped.record(n)["email"]);
    }
    assert_eq!(moved.record("2")["email"], "account1@example.com");
}

#[test]
fn move_to_same_slot_is_a_no_op() {
    let h = sample();
    h.sw.get_sequence_data_migrated().unwrap(); // the org backfill writes once
    let before = h.sequence_bytes();
    assert_eq!(
        h.sw.move_account("1", "1").unwrap(),
        ("1".into(), "1".into(), false)
    );
    assert_eq!(h.sequence_bytes(), before);
}

#[test]
fn move_normalizes_a_padded_target() {
    let h = sample();
    let (_, target, _) = h.sw.move_account("2", "05").unwrap();
    assert_eq!(target, "5");
    assert_eq!(h.record("5")["email"], "account2@example.com");
}

#[test]
fn move_invalid_target_rejected() {
    for bad in ["abc", "0", "-1", "1.5", "", "00"] {
        let h = sample();
        let err = h.sw.move_account("1", bad).unwrap_err();
        assert!(matches!(&err, Error::Validation(_)), "{bad}: {err}");
    }
    let h = sample();
    let err = h.sw.move_account("1", "abc").unwrap_err();
    assert!(err.to_string().contains("got: 'abc'"), "{err}");
}

#[test]
fn move_unknown_account_rejected() {
    let h = sample();
    assert!(matches!(
        h.sw.move_account("nosuch@example.com", "5"),
        Err(Error::AccountNotFound(_))
    ));
}

#[test]
fn move_target_cap() {
    let h = sample();
    let err = h.sw.move_account("1", "100").unwrap_err();
    assert!(matches!(&err, Error::Validation(m) if m.contains("out of range (1-99)")));
    let err =
        h.sw.move_account("1", "99999999999999999999999999")
            .unwrap_err();
    assert!(matches!(&err, Error::Validation(m) if m.contains("out of range")));

    // A table that already grew past 99 keeps its full range usable.
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["150"] = json!({
        "email": "account150@example.com", "uuid": "uuid-150", "added": "2024-01-03T00:00:00Z"});
    data["sequence"].as_array_mut().unwrap().push(json!(150));
    h.write_sequence(&data);
    assert_eq!(
        h.sw.move_account("1", "120").unwrap(),
        ("1".into(), "120".into(), false)
    );
    assert_eq!(h.record("120")["email"], "account1@example.com");
    let err = h.sw.move_account("2", "151").unwrap_err();
    assert!(matches!(&err, Error::Validation(m) if m.contains("out of range")));
}

// -- TestMoveUnreadableSourceIsNotAbsent -----------------------------------

#[cfg(unix)]
#[test]
fn unreadable_enc_aborts_the_move_before_anything_changes() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for platform in [Platform::Linux, Platform::MacOs] {
        let h = Harness::on(platform);
        h.write_sequence(&sample_sequence_data());
        h.sw.store().pin_file_mode(true);
        h.sw.write_account_credentials("2", "account2@example.com", "live-rt")
            .unwrap();
        h.sw.write_account_credentials("1", "account1@example.com", "rt-1")
            .unwrap();
        assert_eq!(
            h.sw.move_account("1", "5").unwrap(),
            ("1".into(), "5".into(), false)
        );
        assert_eq!(
            h.sw.read_account_credentials("5", "account1@example.com"),
            "rt-1"
        );

        let enc = h.sw.backup_enc_path("2", "account2@example.com");
        std::fs::set_permissions(&enc, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = h.sw.move_account("2", "6");
        std::fs::set_permissions(&enc, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            matches!(&result, Err(Error::Config(m)) if m.contains("could not be read")),
            "{platform:?}: {result:?}"
        );
        assert_eq!(h.record("2")["email"], "account2@example.com");
        assert!(!has_slot(&h, "6"));
        assert_eq!(
            h.sw.read_account_credentials("2", "account2@example.com"),
            "live-rt"
        );
    }
}

// -- TestMoveSessionProfileKeychain ----------------------------------------

#[test]
fn move_deletes_the_old_paths_session_keychain_entry() {
    let h = Harness::on(Platform::MacOs);
    h.write_sequence(&sample_sequence_data());
    let email = "account2@example.com";
    let old_dir = h.sw.session_dir("2", email);
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::write(old_dir.join(".credentials.json"), "plaintext-seed").unwrap();
    let service = keychain_service_name(&old_dir.to_string_lossy());
    let account = keychain_account_name(&h.env);
    h.env
        .keychain
        .set(&service, &account, "rotated-generation")
        .unwrap();
    h.sw.move_account("2", "5").unwrap();
    assert!(!old_dir.exists());
    assert!(h.sw.session_dir("5", email).exists());
    assert_eq!(h.env.keychain.get(&service, &account).unwrap(), None);
}

// -- TestMoveAdoptsSessionCredential ---------------------------------------

fn stored() -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "stored-access", "refreshToken": "stored-refresh", "expiresAt": 1}}))
}

fn rotated() -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "fresh-access", "refreshToken": "rotated-refresh",
        "expiresAt": 9999999999999i64}}))
}

const EMAIL: &str = "account2@example.com";

fn seed(h: &Harness, backup: &str, profile: &str, identity: Option<&str>) -> std::path::PathBuf {
    h.sw.store()
        .write_account_credentials("2", EMAIL, backup)
        .unwrap();
    let dir = h.sw.session_dir("2", EMAIL);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".credentials.json"), profile).unwrap();
    let identity = identity.map_or_else(
        || pyjson::dumps(&json!({"oauthAccount": {"emailAddress": EMAIL, "organizationUuid": ""}})),
        str::to_owned,
    );
    std::fs::write(dir.join(".claude.json"), identity).unwrap();
    dir
}

#[test]
fn move_carries_the_profiles_newer_generation() {
    let h = sample();
    seed(&h, &stored(), &rotated(), None);
    h.sw.move_account("2", "5").unwrap();
    assert_eq!(h.sw.read_account_credentials("5", EMAIL), rotated());
    assert!(h.sw.session_dir("5", EMAIL).exists());
    assert_eq!(h.record("5")["email"], EMAIL);
}

#[test]
fn move_keeps_a_backup_that_is_ahead_of_the_profile() {
    let h = sample();
    seed(&h, &rotated(), &stored(), None);
    h.sw.move_account("2", "5").unwrap();
    assert_eq!(h.sw.read_account_credentials("5", EMAIL), rotated());
}

#[test]
fn move_refuses_when_the_ahead_profile_cannot_be_adopted() {
    let h = sample();
    let dir = seed(&h, &stored(), &rotated(), Some("not json{{{"));
    let err = h.sw.move_account("2", "5").unwrap_err();
    assert!(matches!(&err, Error::Session(m) if m.contains("could not be adopted")));
    assert!(!has_slot(&h, "5"));
    assert_eq!(h.record("2")["email"], EMAIL);
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), stored());
    assert!(dir.exists());
    assert_eq!(
        std::fs::read_to_string(dir.join(".credentials.json")).unwrap(),
        rotated()
    );
}
