//! `purge`. Ports `test_switcher.py`'s `TestPurge`, `TestPurgeLegacyCleanup`
//! and `TestPurgeQuarantineWarning`.

use serde_json::json;

use crate::credentials::SECURITY_SERVICE;
use crate::keychain::Keychain;
use crate::paths::legacy_backup_root;
use crate::switcher::KEYRING_SERVICE;
use crate::switcher::testkit::*;
use crate::{Error, Platform};

fn purge(h: &Harness, answer: &str) -> String {
    h.input().push(answer);
    h.sw.purge().unwrap();
    h.stdout()
}

#[test]
fn purge_removes_the_backup_dir_and_every_stored_login() {
    let h = Harness::new();
    h.fleet(2);
    let out = purge(&h, "y");
    assert!(!h.sw.backup_dir.exists());
    assert!(out.contains("This will remove ALL claude-swap data"));
    assert!(out.contains("All stored account credential files"));
    assert!(out.contains("Note: This does NOT affect your current Claude Code login."));
    assert!(out.contains("Removed:"));
    assert!(out.contains("Credential file: .creds-1-account-1@example.test.enc"));
    assert!(out.contains(&format!("Directory: {}", h.sw.backup_dir.display())));
    assert!(out.contains("Purge complete."));
}

#[test]
fn purge_declined_or_end_of_input_removes_nothing() {
    for answer in [Some("n"), None] {
        let h = Harness::new();
        h.fleet(1);
        if let Some(a) = answer {
            h.input().push(a);
        }
        h.sw.purge().unwrap();
        assert!(h.stdout().contains("Cancelled"));
        assert!(h.sw.sequence_file.exists());
    }
}

#[test]
fn purge_with_nothing_stored_says_so() {
    let h = Harness::new();
    let out = purge(&h, "y");
    assert!(out.contains("No claude-swap data found to remove."));
    assert!(out.contains("Purge complete."));
}

#[test]
fn purge_removes_legacy_none_keychain_entries_on_macos() {
    let h = Harness::on(Platform::MacOs);
    h.write_sequence(&json!({
        "activeAccountNumber": 1, "lastUpdated": "2024-01-01T00:00:00Z", "sequence": [1],
        "accounts": {"1": {"email": "user@example.com", "uuid": "", "organizationUuid": "",
            "organizationName": "", "added": "2024-01-01T00:00:00Z"}},
    }));
    let kc = &h.keychain.inner;
    for svc in [SECURITY_SERVICE, KEYRING_SERVICE] {
        for user in [
            "account-1-user@example.com",
            "account-None-user@example.com",
        ] {
            kc.set(svc, user, "x").unwrap();
        }
    }
    let out = purge(&h, "y");
    assert!(kc.items().is_empty(), "{:?}", kc.items());
    assert!(out.contains("All stored account credentials (macOS Keychain and/or files)"));
    assert!(out.contains("Credential: account-None-user@example.com"));
    assert!(out.contains("Legacy keyring credential: account-1-user@example.com"));
    assert!(out.contains("Legacy keyring credential: account-None-user@example.com"));
}

#[test]
fn purge_lists_only_legacy_keyring_items_that_were_there() {
    let h = Harness::on(Platform::MacOs);
    h.write_sequence(&json!({
        "activeAccountNumber": 1, "lastUpdated": "", "sequence": [1],
        "accounts": {"1": {"email": "user@example.com"}},
    }));
    let out = purge(&h, "y");
    assert!(!out.contains("Legacy keyring credential"));
}

#[test]
fn purge_removes_stale_legacy_directory() {
    let h = Harness::new();
    h.init();
    let legacy = legacy_backup_root(&h.env);
    assert_ne!(legacy, h.sw.backup_dir);
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("ghost.txt"), "should be removed").unwrap();
    let out = purge(&h, "y");
    assert!(!legacy.exists());
    assert!(!h.sw.backup_dir.exists());
    assert!(out.contains(&format!("Legacy directory: {}", legacy.display())));
}

#[test]
fn purge_prompt_lists_legacy_when_present_and_omits_it_when_absent() {
    let h = Harness::new();
    h.init();
    let out = purge(&h, "n");
    assert!(out.contains(&h.sw.backup_dir.display().to_string()));
    assert!(!out.contains("Legacy backup directory"));
    let legacy = legacy_backup_root(&h.env);
    std::fs::create_dir_all(&legacy).unwrap();
    let out = purge(&h, "n");
    assert!(out.contains(&format!("Legacy backup directory: {}", legacy.display())));
}

fn quarantine(h: &Harness, count: usize) -> std::path::PathBuf {
    let run_dir =
        h.sw.backup_dir
            .join("history-conflicts")
            .join("2026-07-27T12-00-00");
    let losers = run_dir.join("profile").join("-home-user-app");
    std::fs::create_dir_all(&losers).unwrap();
    for i in 0..count {
        std::fs::write(losers.join(format!("{i}.jsonl")), "the other half\n").unwrap();
    }
    run_dir
}

#[test]
fn prompt_names_the_quarantined_transcripts() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let run_dir = quarantine(&h, 3);
    assert_eq!(h.sw.quarantined_history_files(), 3);
    let out = purge(&h, "n");
    assert!(out.contains("3 quarantined conversation transcript(s)"));
    assert!(out.contains("history-conflicts"));
    assert!(out.contains("ONLY remaining copy"));
    assert!(run_dir.exists());
}

#[test]
fn prompt_omits_the_bullet_when_the_tree_is_empty() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    std::fs::create_dir_all(
        h.sw.backup_dir
            .join("history-conflicts")
            .join("2026-07-27T12-00-00"),
    )
    .unwrap();
    assert!(!purge(&h, "n").contains("history-conflicts"));
}

#[test]
fn purge_still_removes_the_quarantine_tree() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let run_dir = quarantine(&h, 1);
    purge(&h, "y");
    assert!(!run_dir.exists());
}

#[test]
fn purge_leaves_the_shared_history_lock() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let lock = h.home.join(".claude").join(".cswap-history-migration.lock");
    std::fs::write(&lock, "").unwrap();
    purge(&h, "y");
    assert!(!h.sw.backup_dir.exists());
    assert!(lock.exists());
}

#[test]
fn purge_lists_and_removes_session_profiles() {
    let h = Harness::new();
    h.fleet(1);
    let profile = h.sw.session_dir("1", "account-1@example.test");
    std::fs::create_dir_all(&profile).unwrap();
    let out = purge(&h, "y");
    assert!(out.contains("All session profiles and their Keychain entries"));
    assert!(out.contains("Session profiles: "));
    assert!(!profile.exists());
}

#[test]
fn purge_refuses_while_a_session_record_cannot_be_read() {
    let h = Harness::new();
    h.fleet(1);
    let profile = h.sw.session_dir("1", "account-1@example.test");
    let sessions = profile.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("123.json"), "{not json").unwrap();
    let err = h.sw.purge().unwrap_err();
    assert!(
        matches!(&err, Error::Session(m) if m.contains("could not be read")),
        "{err}"
    );
    assert!(h.sw.backup_dir.exists());
}

#[test]
fn purge_refuses_inside_a_session_shell() {
    let h = Harness::with_env(Platform::Linux, |env| {
        let dir = crate::paths::backup_root(&env).join("sessions").join("1-x");
        env.with_var("CLAUDE_CONFIG_DIR", dir.as_os_str())
    });
    h.init();
    std::fs::create_dir_all(h.sw.backup_dir.join("sessions").join("1-x")).unwrap();
    assert!(matches!(h.sw.purge().unwrap_err(), Error::Switch(_)));
    assert!(h.sw.backup_dir.exists());
}
