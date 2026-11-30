//! The profile-side cases of `TestGuards` (the switch, remove and purge
//! guards are ported with the switcher's tests).

use super::kit::*;
use crate::credentials::services::keychain_service_name;
use crate::macos_keychain::keychain_account_name;
use crate::session::{is_session_stale, mark_session_stale};

fn seeded_profile(s: &S) -> (String, String) {
    let dir = s.session_dir();
    write(dir.join(".credentials.json"), "old creds");
    write(dir.join(".claude.json"), r#"{"projects": {}}"#);
    let item = (
        keychain_service_name(&dir.to_string_lossy()),
        keychain_account_name(&s.h.env),
    );
    s.h.env.keychain.set(&item.0, &item.1, "creds").unwrap();
    item
}

#[test]
fn invalidate_session_credentials_keeps_history() {
    let s = S::new();
    let (service, account) = seeded_profile(&s);
    s.sw()
        .invalidate_session_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL)
        .unwrap();
    let dir = s.session_dir();
    assert!(!dir.join(".credentials.json").exists());
    assert!(dir.join(".claude.json").exists());
    assert_eq!(s.h.env.keychain.get(&service, &account).unwrap(), None);
}

#[test]
fn backup_credential_write_invalidates_stale_profile() {
    let s = S::new();
    let (service, account) = seeded_profile(&s);
    s.sw()
        .write_account_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL, &rotated_creds())
        .unwrap();
    let dir = s.session_dir();
    assert!(!dir.join(".credentials.json").exists());
    assert!(dir.join(".claude.json").exists(), "history preserved");
    assert_eq!(s.h.env.keychain.get(&service, &account).unwrap(), None);
}

#[test]
fn backup_credential_write_leaves_a_live_profile_alone_but_marks_it_stale() {
    let s = S::new();
    let dir = s.session_dir();
    make_live(&dir);
    write(dir.join(".credentials.json"), "live session creds");
    s.sw()
        .write_account_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL, &rotated_creds())
        .unwrap();
    assert_eq!(read(dir.join(".credentials.json")), "live session creds");
    assert!(is_session_stale(&dir));
}

#[test]
fn deleting_a_profile_takes_its_stale_marker_with_it() {
    for dir_still_there in [true, false] {
        let s = S::new();
        let dir = s.session_dir();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(mark_session_stale(&s.h.env, &dir));
        if !dir_still_there {
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(is_session_stale(&dir));
        }
        s.sw()
            .delete_session_profile(ACCOUNT_NUM, ACCOUNT_EMAIL)
            .unwrap();
        assert!(!dir.exists());
        assert!(!is_session_stale(&dir), "dir_still_there={dir_still_there}");
    }
}
