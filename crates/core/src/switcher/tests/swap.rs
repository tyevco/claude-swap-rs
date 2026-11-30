//! Ports `tests/test_swap_accounts.py`. The `SpyLock` tests have no
//! counterpart (the lock is not injectable); `swap_holds_the_account_lock`
//! checks the lock from outside instead. The `_write_json` publish tests
//! (fchmod, rename refusal, temp privacy) are covered by `fsutil`'s own
//! tests, and NaN cannot be represented in a `serde_json::Value`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use crate::Error;
use crate::credentials::keychain_service_name;
use crate::macos_keychain::keychain_account_name;
use crate::switcher::Fault;
use crate::switcher::testkit::*;
use crate::{Platform, pyjson};

fn staging_files(h: &Harness) -> Vec<String> {
    std::fs::read_dir(&h.sw.credentials_dir)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(".swap-staging-"))
                .collect()
        })
        .unwrap_or_default()
}

fn sample() -> Harness {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    h
}

fn with_org() -> Harness {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data_with_org());
    h
}

const EMAIL: &str = "user@example.com";

#[test]
fn swap_by_number() {
    let h = sample();
    assert_eq!(
        h.sw.swap_accounts("1", "2").unwrap(),
        ("1".into(), "2".into())
    );
    let data = h.seq();
    assert_eq!(data["accounts"]["1"]["email"], "account2@example.com");
    assert_eq!(data["accounts"]["2"]["email"], "account1@example.com");
}

#[test]
fn swap_moves_active_number_with_account() {
    let h = sample();
    h.sw.swap_accounts("1", "2").unwrap();
    let data = h.seq();
    assert_eq!(data["activeAccountNumber"], json!(2));
    assert_eq!(data["accounts"]["2"]["email"], "account1@example.com");
}

#[test]
fn swap_keeps_sequence_sorted() {
    let h = sample();
    h.sw.swap_accounts("1", "2").unwrap();
    assert_eq!(h.seq()["sequence"], json!([1, 2]));
}

#[test]
fn swap_by_email_and_alias_carries_the_alias() {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["2"]["alias"] = json!("dev");
    h.write_sequence(&data);
    assert_eq!(
        h.sw.swap_accounts("account1@example.com", "dev").unwrap(),
        ("1".into(), "2".into())
    );
    assert_eq!(h.record("1")["alias"], "dev");
    assert!(!h.record("2").contains_key("alias"));
}

#[test]
fn swap_moves_credential_and_config_backups() {
    let h = sample();
    h.sw.write_account_credentials("1", "account1@example.com", "creds-one")
        .unwrap();
    h.sw.write_account_config("1", "account1@example.com", "config-one")
        .unwrap();
    h.sw.write_account_credentials("2", "account2@example.com", "creds-two")
        .unwrap();
    h.sw.write_account_config("2", "account2@example.com", "config-two")
        .unwrap();
    h.sw.swap_accounts("1", "2").unwrap();
    let s = &h.sw;
    assert_eq!(
        s.read_account_credentials("2", "account1@example.com"),
        "creds-one"
    );
    assert_eq!(
        s.read_account_config("2", "account1@example.com").unwrap(),
        "config-one"
    );
    assert_eq!(
        s.read_account_credentials("1", "account2@example.com"),
        "creds-two"
    );
    assert_eq!(
        s.read_account_config("1", "account2@example.com").unwrap(),
        "config-two"
    );
    assert_eq!(s.read_account_credentials("1", "account1@example.com"), "");
    assert_eq!(s.read_account_credentials("2", "account2@example.com"), "");
}

#[test]
fn swap_with_one_slot_missing_backups() {
    let h = sample();
    h.sw.write_account_credentials("1", "account1@example.com", "creds-one")
        .unwrap();
    h.sw.swap_accounts("1", "2").unwrap();
    assert_eq!(
        h.sw.read_account_credentials("2", "account1@example.com"),
        "creds-one"
    );
    assert_eq!(
        h.sw.read_account_credentials("1", "account2@example.com"),
        ""
    );
}

#[test]
fn swap_refusals() {
    let h = sample();
    assert!(matches!(
        h.sw.swap_accounts("1", "1"),
        Err(Error::Validation(_))
    ));
    assert!(matches!(
        h.sw.swap_accounts("1", "nosuch@example.com"),
        Err(Error::AccountNotFound(_))
    ));
    assert!(matches!(
        h.sw.swap_accounts("1", "7"),
        Err(Error::AccountNotFound(m)) if m == "Account-7 does not exist"
    ));
    let empty = Harness::new();
    assert!(matches!(
        empty.sw.swap_accounts("1", "2"),
        Err(Error::Config(_))
    ));
}

#[test]
fn swap_same_email_accounts() {
    let h = with_org();
    h.sw.write_account_credentials("1", EMAIL, "creds-org")
        .unwrap();
    h.sw.write_account_credentials("2", EMAIL, "creds-personal")
        .unwrap();
    h.sw.swap_accounts("1", "2").unwrap();
    assert_eq!(h.sw.read_account_credentials("1", EMAIL), "creds-personal");
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), "creds-org");
    assert_eq!(h.record("2")["organizationUuid"], "org-uuid-5678");
    assert!(staging_files(&h).is_empty());
}

/// Fail `_write_account_credentials` from its `from`-th call on (1-based),
/// for `until` calls (or forever).
fn fail_writes(h: &Harness, from: usize, until: Option<usize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    h.inject(move |at| {
        if let Fault::WriteAccountCredentials { .. } = at {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= from && until.is_none_or(|u| n < u) {
                return Err(injected("disk full"));
            }
        }
        Ok(())
    });
}

#[test]
fn swap_same_email_partial_failure_rolls_back() {
    let h = with_org();
    h.sw.write_account_credentials("1", EMAIL, "creds-org")
        .unwrap();
    h.sw.write_account_credentials("2", EMAIL, "creds-personal")
        .unwrap();
    fail_writes(&h, 2, Some(3));
    assert!(matches!(h.sw.swap_accounts("1", "2"), Err(Error::Io(_))));
    h.heal();
    assert_eq!(h.sw.read_account_credentials("1", EMAIL), "creds-org");
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), "creds-personal");
    let data = h.seq();
    assert_eq!(data["accounts"]["1"]["organizationUuid"], "org-uuid-5678");
    assert_eq!(data["activeAccountNumber"], json!(1));
    assert!(staging_files(&h).is_empty());
}

#[test]
fn swap_same_email_persistent_failure_keeps_staged_copy() {
    let h = with_org();
    h.sw.write_account_credentials("1", EMAIL, "creds-org")
        .unwrap();
    h.sw.write_account_credentials("2", EMAIL, "creds-personal")
        .unwrap();
    fail_writes(&h, 2, None);
    assert!(matches!(h.sw.swap_accounts("1", "2"), Err(Error::Io(_))));
    h.heal();
    assert_eq!(h.sw.read_account_credentials("1", EMAIL), "creds-org");
    let staged = h.sw.credentials_dir.join(".swap-staging-creds-2.json");
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), "creds-personal");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&staged).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(h.stdout().contains("Swap rollback was incomplete"));
}

#[test]
fn swap_same_email_rollback_restores_empty_slot() {
    let h = with_org();
    h.sw.write_account_credentials("1", EMAIL, "creds-org")
        .unwrap();
    h.inject(|at| match at {
        Fault::WriteJson { .. } => Err(injected("disk full")),
        _ => Ok(()),
    });
    assert!(matches!(h.sw.swap_accounts("1", "2"), Err(Error::Io(_))));
    h.heal();
    assert_eq!(h.sw.read_account_credentials("1", EMAIL), "creds-org");
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), "");
    assert_eq!(h.record("1")["organizationUuid"], "org-uuid-5678");
    assert!(staging_files(&h).is_empty());
}

#[test]
fn swap_same_email_one_sided_clears_destination() {
    let h = with_org();
    h.sw.write_account_credentials("1", EMAIL, "creds-org")
        .unwrap();
    h.sw.swap_accounts("1", "2").unwrap();
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), "creds-org");
    assert_eq!(h.sw.read_account_credentials("1", EMAIL), "");
    assert_eq!(h.record("2")["organizationUuid"], "org-uuid-5678");
}

#[test]
fn swap_clears_stale_destination_key() {
    let h = sample();
    h.sw.write_account_credentials("2", "account1@example.com", "stale-foreign")
        .unwrap();
    h.sw.swap_accounts("1", "2").unwrap();
    assert_eq!(
        h.sw.read_account_credentials("2", "account1@example.com"),
        ""
    );
}

#[test]
fn swap_refuses_leftover_staging() {
    let h = with_org();
    h.sw.write_account_credentials("1", EMAIL, "creds-org")
        .unwrap();
    h.sw.write_account_credentials("2", EMAIL, "creds-personal")
        .unwrap();
    let leftover = h.sw.credentials_dir.join(".swap-staging-creds-1.json");
    std::fs::write(&leftover, "only-surviving-copy").unwrap();
    let err = h.sw.swap_accounts("1", "2").unwrap_err();
    assert!(
        matches!(&err, Error::Config(m) if m.contains("interrupted swap")),
        "{err}"
    );
    assert_eq!(
        std::fs::read_to_string(&leftover).unwrap(),
        "only-surviving-copy"
    );
    assert_eq!(h.sw.read_account_credentials("1", EMAIL), "creds-org");
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), "creds-personal");
    assert_eq!(h.record("1")["organizationUuid"], "org-uuid-5678");
}

#[test]
fn swap_failed_required_clear_aborts_commit() {
    let h = with_org();
    h.sw.write_account_credentials("1", EMAIL, "creds-org")
        .unwrap();
    h.inject(|at| match at {
        Fault::DeleteAccountCredentialsStrict {
            account_num: "1", ..
        } => Err(Error::Credential(
            "Could not clear stored credentials for slot 1 — aborting before commit".into(),
        )),
        _ => Ok(()),
    });
    let err = h.sw.swap_accounts("1", "2").unwrap_err();
    assert!(matches!(&err, Error::Credential(m) if m.contains("aborting before commit")));
    h.heal();
    assert_eq!(h.record("1")["organizationUuid"], "org-uuid-5678");
    assert_eq!(h.sw.read_account_credentials("1", EMAIL), "creds-org");
    assert_eq!(h.sw.read_account_credentials("2", EMAIL), "");
}

#[test]
fn swap_same_email_clears_prev_generations() {
    let h = with_org();
    h.sw.write_account_credentials("1", EMAIL, "creds-org")
        .unwrap();
    h.sw.write_account_credentials("2", EMAIL, "creds-personal")
        .unwrap();
    h.sw.swap_accounts("1", "2").unwrap();
    let prevs: Vec<_> = std::fs::read_dir(&h.sw.credentials_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".enc.prev"))
        .collect();
    assert!(prevs.is_empty());
    assert_eq!(h.sw.store().read_previous_backup("1", EMAIL), "");
    assert_eq!(h.sw.store().read_previous_backup("2", EMAIL), "");
}

#[test]
fn swap_holds_the_account_lock() {
    let h = sample();
    let held =
        crate::locking::FileLock::hold(&h.env, &h.sw.lock_file, std::time::Duration::ZERO).unwrap();
    // While another holder has it, swap waits out its budget and refuses.
    let other = h.switcher();
    let started = std::thread::spawn(move || other.swap_accounts("1", "2").map(|_| ()));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        h.record("1")["email"],
        "account1@example.com",
        "swap ran under a held lock"
    );
    drop(held);
    started.join().unwrap().unwrap();
    assert_eq!(h.record("1")["email"], "account2@example.com");
}

#[test]
fn swap_moves_session_profiles() {
    let h = sample();
    let session_a = h.sw.session_dir("1", "account1@example.com");
    std::fs::create_dir_all(&session_a).unwrap();
    std::fs::write(session_a.join("marker.txt"), "history-of-account-one").unwrap();
    h.sw.swap_accounts("1", "2").unwrap();
    let moved = h.sw.session_dir("2", "account1@example.com");
    assert_eq!(
        std::fs::read_to_string(moved.join("marker.txt")).unwrap(),
        "history-of-account-one"
    );
    assert!(!session_a.exists());
}

#[test]
fn swap_moves_both_session_profiles_with_a_shared_email() {
    let h = with_org();
    for num in ["1", "2"] {
        let dir = h.sw.session_dir(num, EMAIL);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker.txt"), format!("history-{num}")).unwrap();
    }
    h.sw.swap_accounts("1", "2").unwrap();
    assert_eq!(
        std::fs::read_to_string(h.sw.session_dir("2", EMAIL).join("marker.txt")).unwrap(),
        "history-1"
    );
    assert_eq!(
        std::fs::read_to_string(h.sw.session_dir("1", EMAIL).join("marker.txt")).unwrap(),
        "history-2"
    );
}

// -- TestSwapUnreadableSourceIsNotAbsent -----------------------------------

#[cfg(unix)]
#[test]
fn unreadable_enc_aborts_the_swap_before_anything_changes() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return; // needs POSIX permission semantics (non-root)
    }
    for platform in [Platform::Linux, Platform::MacOs] {
        let h = Harness::on(platform);
        h.write_sequence(&sample_sequence_data());
        // File store on the macOS arm too: there must be an .enc to chmod.
        h.sw.store().pin_file_mode(true);
        h.sw.write_account_credentials("1", "account1@example.com", "rt-1")
            .unwrap();
        h.sw.write_account_credentials("2", "account2@example.com", "rt-2")
            .unwrap();
        // Control: both readable, the swap lands and swaps back.
        h.sw.swap_accounts("1", "2").unwrap();
        assert_eq!(
            h.sw.read_account_credentials("2", "account1@example.com"),
            "rt-1"
        );
        h.sw.swap_accounts("1", "2").unwrap();

        let enc = h.sw.backup_enc_path("2", "account2@example.com");
        std::fs::set_permissions(&enc, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = h.sw.swap_accounts("1", "2");
        std::fs::set_permissions(&enc, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            matches!(&result, Err(Error::Config(m)) if m.contains("could not be read")),
            "{platform:?}: {result:?}"
        );
        let data = h.seq();
        assert_eq!(data["accounts"]["1"]["email"], "account1@example.com");
        assert_eq!(data["accounts"]["2"]["email"], "account2@example.com");
        assert_eq!(
            h.sw.read_account_credentials("1", "account1@example.com"),
            "rt-1"
        );
        assert_eq!(
            h.sw.read_account_credentials("2", "account2@example.com"),
            "rt-2"
        );
    }
}

#[test]
fn absent_sources_still_swap() {
    let h = sample();
    assert_eq!(
        h.sw.swap_accounts("1", "2").unwrap(),
        ("1".into(), "2".into())
    );
    assert_eq!(h.record("1")["email"], "account2@example.com");
}

// -- staging ---------------------------------------------------------------

#[test]
fn staging_writes_private_copies_and_cleans_up_on_failure() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let staged =
        h.sw.stage_overlap_material(&[("1", "creds-one", "config-one"), ("2", "creds-two", "")])
            .unwrap();
    let keys: Vec<&str> = staged.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["creds-1", "config-1", "creds-2"]);
    assert_eq!(std::fs::read_to_string(&staged[0].1).unwrap(), "creds-one");
    h.sw.discard_staging(&staged);
    assert!(staging_files(&h).is_empty());

    // A leftover for the second slot: the first slot's fresh copies are
    // removed, the leftover is not.
    let leftover = h.sw.credentials_dir.join(".swap-staging-creds-2.json");
    std::fs::write(&leftover, "keep").unwrap();
    let err =
        h.sw.stage_overlap_material(&[("1", "creds-one", "config-one"), ("2", "creds-two", "")])
            .unwrap_err();
    assert!(matches!(&err, Error::Config(m) if m.contains("interrupted swap")));
    assert_eq!(
        staging_files(&h),
        vec![".swap-staging-creds-2.json".to_owned()]
    );
    assert_eq!(std::fs::read_to_string(&leftover).unwrap(), "keep");
}

// -- TestSwapSessionProfileKeychain ----------------------------------------

#[test]
fn swap_deletes_both_old_paths_session_keychain_entries() {
    let h = Harness::on(Platform::MacOs);
    h.write_sequence(&sample_sequence_data());
    let account = keychain_account_name(&h.env);
    let mut services = Vec::new();
    for (num, email) in [("1", "account1@example.com"), ("2", "account2@example.com")] {
        let old_dir = h.sw.session_dir(num, email);
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join(".credentials.json"), "plaintext-seed").unwrap();
        let service = keychain_service_name(&old_dir.to_string_lossy());
        h.env
            .keychain
            .set(&service, &account, &format!("rotated-{num}"))
            .unwrap();
        services.push(service);
    }
    h.sw.swap_accounts("1", "2").unwrap();
    assert!(h.sw.session_dir("2", "account1@example.com").exists());
    assert!(h.sw.session_dir("1", "account2@example.com").exists());
    for service in services {
        assert_eq!(h.env.keychain.get(&service, &account).unwrap(), None);
    }
}

// -- TestSwapAdoptsSessionCredentials --------------------------------------

fn creds(token: &str, expires_at: i64) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": token, "refreshToken": format!("rt-{token}"), "expiresAt": expires_at}}))
}

fn seed_profile(
    h: &Harness,
    num: &str,
    email: &str,
    backup: &str,
    profile: &str,
    identity: Option<&str>,
) {
    // The pure store write: a session that rotated AFTER the backup was taken.
    h.sw.store()
        .write_account_credentials(num, email, backup)
        .unwrap();
    let dir = h.sw.session_dir(num, email);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".credentials.json"), profile).unwrap();
    let identity = identity.map_or_else(
        || pyjson::dumps(&json!({"oauthAccount": {"emailAddress": email, "organizationUuid": ""}})),
        str::to_owned,
    );
    std::fs::write(dir.join(".claude.json"), identity).unwrap();
}

#[test]
fn swap_carries_both_profiles_newer_generations() {
    let h = sample();
    for (num, email) in [("1", "account1@example.com"), ("2", "account2@example.com")] {
        seed_profile(
            &h,
            num,
            email,
            &creds(&format!("stored-{num}"), 1),
            &creds(&format!("fresh-{num}"), 9999999999999),
            None,
        );
    }
    h.sw.swap_accounts("1", "2").unwrap();
    assert_eq!(
        h.sw.read_account_credentials("2", "account1@example.com"),
        creds("fresh-1", 9999999999999)
    );
    assert_eq!(
        h.sw.read_account_credentials("1", "account2@example.com"),
        creds("fresh-2", 9999999999999)
    );
}

#[test]
fn swap_refuses_when_an_ahead_profile_cannot_be_adopted() {
    let h = sample();
    seed_profile(
        &h,
        "1",
        "account1@example.com",
        &creds("stored-1", 1),
        &creds("fresh-1", 9999999999999),
        Some("not json{{{"),
    );
    seed_profile(
        &h,
        "2",
        "account2@example.com",
        &creds("stored-2", 1),
        &creds("fresh-2", 9999999999999),
        None,
    );
    let err = h.sw.swap_accounts("1", "2").unwrap_err();
    assert!(
        matches!(&err, Error::Session(m) if m.contains("could not be adopted")),
        "{err}"
    );
    assert_eq!(h.record("1")["email"], "account1@example.com");
    assert_eq!(h.record("2")["email"], "account2@example.com");
    assert_eq!(
        h.sw.read_account_credentials("1", "account1@example.com"),
        creds("stored-1", 1)
    );
    assert!(h.sw.session_dir("1", "account1@example.com").exists());
}
