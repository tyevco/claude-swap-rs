//! Ports `tests/test_migrations.py`. The Python suite spies on
//! `macos_keychain.get_password`; here a [`SpyKeychain`] stands in for the
//! Keychain the switcher's environment carries, recording every read (with
//! the bound a waiting read asked for) and answering through an optional
//! override.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::credentials::SECURITY_SERVICE;
use crate::keychain::{Keychain, MemoryKeychain};
use crate::switcher::testkit::Harness;
use crate::testlog;

const EMAIL: &str = "a@example.com";
const LEGACY_USER: &str = "account-1-a@example.com";
const LEGACY_NONE_USER: &str = "account-None-a@example.com";
const EMAIL_B: &str = "b@example.com";
const EMAIL_C: &str = "c@example.com";
const LEGACY_USER_B: &str = "account-2-b@example.com";
const LEGACY_USER_C: &str = "account-3-c@example.com";

type ReadHook = Box<
    dyn Fn(&MemoryKeychain, &str, &str, Option<Duration>) -> Result<Option<String>> + Send + Sync,
>;

/// One read: (service, account, the bound a waiting read asked for).
type Read = (String, String, Option<Duration>);

#[derive(Default)]
struct SpyKeychain {
    inner: MemoryKeychain,
    reads: Mutex<Vec<Read>>,
    hook: Mutex<Option<ReadHook>>,
    /// `exists` answers false whatever is stored (a failed lookup).
    exists_fails: AtomicBool,
    /// Deletes from the legacy service fail.
    legacy_delete_fails: AtomicBool,
}

impl SpyKeychain {
    fn seed(&self, service: &str, account: &str, value: &str) {
        self.inner.set(service, account, value).unwrap();
    }

    fn stored(&self, service: &str, account: &str) -> Option<String> {
        self.inner.get(service, account).unwrap()
    }

    fn answer(
        &self,
        f: impl Fn(&MemoryKeychain, &str, &str, Option<Duration>) -> Result<Option<String>>
        + Send
        + Sync
        + 'static,
    ) {
        *self.hook.lock().unwrap() = Some(Box::new(f));
    }

    fn heal(&self) {
        *self.hook.lock().unwrap() = None;
    }

    fn read(&self, service: &str, account: &str, wait: Option<Duration>) -> Result<Option<String>> {
        self.reads
            .lock()
            .unwrap()
            .push((service.into(), account.into(), wait));
        match self.hook.lock().unwrap().as_ref() {
            Some(f) => f(&self.inner, service, account, wait),
            None => self.inner.get(service, account),
        }
    }

    /// The accounts read from the legacy service, in order.
    fn legacy_reads(&self) -> Vec<String> {
        self.legacy().into_iter().map(|(a, _)| a).collect()
    }

    /// The bound each legacy read asked for; `None` is the default bound.
    fn legacy_waits(&self) -> Vec<Option<Duration>> {
        self.legacy().into_iter().map(|(_, w)| w).collect()
    }

    fn legacy(&self) -> Vec<(String, Option<Duration>)> {
        self.reads
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _, _)| s == KEYRING_SERVICE)
            .map(|(_, a, w)| (a.clone(), *w))
            .collect()
    }

    fn reset(&self) {
        self.reads.lock().unwrap().clear();
    }
}

impl Keychain for SpyKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        self.read(service, account, None)
    }
    fn get_waiting(
        &self,
        service: &str,
        account: &str,
        timeout: Duration,
    ) -> Result<Option<String>> {
        self.read(service, account, Some(timeout))
    }
    fn exists(&self, service: &str, account: &str) -> bool {
        !self.exists_fails.load(Ordering::SeqCst) && self.inner.exists(service, account)
    }
    fn set(&self, service: &str, account: &str, value: &str) -> Result<()> {
        self.inner.set(service, account, value)
    }
    fn delete(&self, service: &str, account: &str) -> Result<()> {
        if service == KEYRING_SERVICE && self.legacy_delete_fails.load(Ordering::SeqCst) {
            return Err(Error::Keychain(
                "security delete-generic-password failed (rc=1)".into(),
            ));
        }
        self.inner.delete(service, account)
    }
}

/// A switcher on `platform` over a [`SpyKeychain`], with its directories
/// created (`_make_switcher`).
fn make(platform: Platform) -> (Harness, Arc<SpyKeychain>) {
    let spy = Arc::new(SpyKeychain::default());
    let k = spy.clone();
    let h = Harness::with_env(platform, move |env| env.with_keychain(k));
    h.sw.setup_directories().unwrap();
    (h, spy)
}

fn interactive(h: &mut Harness) {
    h.sw.interactive = true;
}

/// `_seed_sequence`.
fn seed_sequence(h: &Harness, accounts: Value) {
    let seq: Vec<Value> = accounts
        .as_object()
        .unwrap()
        .keys()
        .filter_map(|k| k.parse::<i64>().ok())
        .map(Value::from)
        .collect();
    h.write_sequence(&json!({
        "activeAccountNumber": null,
        "lastUpdated": "2024-01-01T00:00:00Z",
        "sequence": seq,
        "accounts": accounts,
    }));
}

fn backup(h: &Harness, num: &str, email: &str) -> String {
    h.sw.read_account_credentials(num, email)
}

fn applied(h: &Harness) -> Vec<String> {
    load_applied(&h.sw).keys().cloned().collect()
}

fn migrate(h: &Harness) -> Result<bool> {
    migrate_macos_keyring_to_security(&h.sw)
}

fn incomplete(r: Result<bool>) -> String {
    match r {
        Err(Error::Migration(m)) => m,
        other => panic!("expected an incomplete migration, got {other:?}"),
    }
}

// -- the runner ---------------------------------------------------------------

#[test]
fn noop_when_backup_dir_absent() {
    let h = Harness::on(Platform::MacOs);
    assert!(!h.sw.backup_dir.exists());
    run_migrations(&h.sw);
    assert!(!h.sw.backup_dir.exists());
}

#[test]
fn retired_state_entries_are_kept() {
    let (h, _) = make(Platform::MacOs);
    std::fs::write(
        h.sw.backup_dir.join(STATE_FILENAME),
        r#"{"version": 1, "applied": {"windows_keyring_to_files": "2026-01-01T00:00:00Z"}}"#,
    )
    .unwrap();
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));

    run_migrations(&h.sw);

    let mut got = applied(&h);
    got.sort();
    assert_eq!(
        got,
        ["macos_keyring_to_security", "windows_keyring_to_files"]
    );
}

#[test]
fn a_corrupt_state_file_reads_as_nothing_applied() {
    let (h, _) = make(Platform::MacOs);
    std::fs::write(h.sw.backup_dir.join(STATE_FILENAME), "{torn").unwrap();
    assert!(load_applied(&h.sw).is_empty());
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    run_migrations(&h.sw);
    assert_eq!(applied(&h), ["macos_keyring_to_security"]);
}

#[test]
fn a_skipped_migration_is_not_recorded() {
    let (h, _) = make(Platform::Linux);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    run_migrations(&h.sw);
    assert!(!h.sw.backup_dir.join(STATE_FILENAME).exists());
}

#[test]
fn switcher_new_runs_the_migrations() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");

    let sw = Switcher::new(h.env.clone(), h.sw.console.clone(), false).unwrap();

    assert_eq!(applied(&h), ["macos_keyring_to_security"]);
    assert_eq!(backup(&h, "1", EMAIL), "sekret");
    drop(sw);
}

// -- Windows uses the file backend -------------------------------------------

#[test]
fn windows_round_trip_through_files() {
    let (h, _) = make(Platform::Windows);
    assert!(h.sw.uses_file_backup_backend());
    h.sw.write_account_credentials("1", EMAIL, "secret")
        .unwrap();
    let cred_file = h.sw.credentials_dir.join(format!(".creds-1-{EMAIL}.enc"));
    assert!(cred_file.exists());
    assert_eq!(backup(&h, "1", EMAIL), "secret");
    h.sw.delete_account_credentials("1", EMAIL);
    assert_eq!(backup(&h, "1", EMAIL), "");
    assert!(!cred_file.exists());
}

#[test]
fn windows_purge_removes_credential_files() {
    let (h, _) = make(Platform::Windows);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    h.sw.write_account_credentials("1", EMAIL, "secret")
        .unwrap();
    let cred_file = h.sw.credentials_dir.join(format!(".creds-1-{EMAIL}.enc"));
    assert!(cred_file.exists());
    h.input().push("y");
    h.sw.purge().unwrap();
    assert!(!cred_file.exists());
}

// -- macOS keyring to security ------------------------------------------------

#[test]
fn non_macos_skips() {
    let (h, _) = make(Platform::Linux);
    assert!(!migrate(&h).unwrap());
}

#[test]
fn no_sequence_skips() {
    let (h, _) = make(Platform::MacOs);
    assert!(!h.sw.sequence_file.exists());
    assert!(!migrate(&h).unwrap());
}

#[test]
fn corrupt_sequence_skips() {
    let (h, _) = make(Platform::MacOs);
    std::fs::write(&h.sw.sequence_file, "{torn").unwrap();
    assert!(!migrate(&h).unwrap());
}

#[test]
fn empty_accounts_completes() {
    let (h, _) = make(Platform::MacOs);
    seed_sequence(&h, json!({}));
    assert!(migrate(&h).unwrap());
}

#[test]
fn relocates_legacy_item_and_removes_it() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");

    assert!(migrate(&h).unwrap());

    assert_eq!(backup(&h, "1", EMAIL), "sekret");
    assert_eq!(spy.stored(KEYRING_SERVICE, LEGACY_USER), None);
    assert!(h.stderr().contains("migrated 1 macOS credential"));
}

#[test]
fn canonical_wins_and_the_stale_none_duplicate_is_removed() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "canonical");
    spy.seed(KEYRING_SERVICE, LEGACY_NONE_USER, "stale");

    assert!(migrate(&h).unwrap());

    assert_eq!(backup(&h, "1", EMAIL), "canonical");
    assert_eq!(spy.stored(KEYRING_SERVICE, LEGACY_USER), None);
    assert_eq!(spy.stored(KEYRING_SERVICE, LEGACY_NONE_USER), None);
}

#[test]
fn failed_legacy_delete_warns_but_completes() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");
    spy.legacy_delete_fails.store(true, Ordering::SeqCst);
    testlog::capture();

    assert!(migrate(&h).unwrap());

    assert_eq!(backup(&h, "1", EMAIL), "sekret");
    assert_eq!(
        spy.stored(KEYRING_SERVICE, LEGACY_USER).as_deref(),
        Some("sekret")
    );
    let warnings = testlog::at(log::Level::Warn).join(" ");
    assert!(warnings.contains("left behind") && warnings.contains(LEGACY_USER));
}

#[test]
fn account_none_item_is_used_when_the_email_is_unique() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_NONE_USER, "sekret");

    assert!(migrate(&h).unwrap());
    assert_eq!(backup(&h, "1", EMAIL), "sekret");
    assert_eq!(spy.stored(KEYRING_SERVICE, LEGACY_NONE_USER), None);
}

#[test]
fn account_none_item_is_ignored_for_a_duplicate_email() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}, "2": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_NONE_USER, "sekret");

    // Ambiguous: neither slot takes it, and it stays (it may be the only copy).
    assert!(migrate(&h).unwrap());
    assert_eq!(backup(&h, "1", EMAIL), "");
    assert_eq!(backup(&h, "2", EMAIL), "");
    assert_eq!(
        spy.stored(KEYRING_SERVICE, LEGACY_NONE_USER).as_deref(),
        Some("sekret")
    );
}

#[test]
fn shared_email_keeps_the_none_item_after_a_canonical_migration() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}, "2": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "canonical");
    spy.seed(KEYRING_SERVICE, LEGACY_NONE_USER, "whose?");

    assert!(migrate(&h).unwrap());

    assert_eq!(backup(&h, "1", EMAIL), "canonical");
    assert_eq!(spy.stored(KEYRING_SERVICE, LEGACY_USER), None);
    assert_eq!(
        spy.stored(KEYRING_SERVICE, LEGACY_NONE_USER).as_deref(),
        Some("whose?")
    );
}

#[test]
fn precheck_skips_legacy_reads_when_already_migrated() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    h.sw.write_account_credentials("1", EMAIL, "already")
        .unwrap();

    assert!(migrate(&h).unwrap());
    assert!(spy.legacy_reads().is_empty());
}

#[test]
fn no_legacy_item_is_benign_skip() {
    let (h, _) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    assert!(migrate(&h).unwrap());
    assert_eq!(backup(&h, "1", EMAIL), "");
}

#[test]
fn read_back_mismatch_fails_and_keeps_the_legacy_item() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");
    // The security service reads "" in the pre-check, then disagrees with
    // what was written.
    let security_reads = Mutex::new(0);
    spy.answer(move |inner, service, account, _| {
        if service == SECURITY_SERVICE {
            let mut n = security_reads.lock().unwrap();
            *n += 1;
            return Ok(match *n {
                1 => None,
                _ => Some("WRONG".into()),
            });
        }
        inner.get(service, account)
    });

    incomplete(migrate(&h));
    spy.heal();

    // The bad copy was dropped for the retry; the legacy item is intact.
    assert_eq!(spy.stored(SECURITY_SERVICE, LEGACY_USER), None);
    assert_eq!(backup(&h, "1", EMAIL), "");
    assert_eq!(
        spy.stored(KEYRING_SERVICE, LEGACY_USER).as_deref(),
        Some("sekret")
    );
}

#[test]
fn locked_legacy_read_defers() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");
    spy.answer(|inner, service, account, _| {
        if service == KEYRING_SERVICE {
            return Err(Error::Keychain("locked".into()));
        }
        inner.get(service, account)
    });

    // A failed read is a real failure (retry), never "nothing to migrate".
    incomplete(migrate(&h));
    spy.heal();
    assert_eq!(backup(&h, "1", EMAIL), "");
}

#[test]
fn security_keychain_unusable_defers_and_writes_no_enc() {
    // The pre-check's Keychain-only read fails: defer, rather than take an
    // `.enc` for "already migrated" or write the legacy credential to a file.
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.answer(|inner, service, account, _| {
        if service == SECURITY_SERVICE {
            return Err(Error::Keychain("locked".into()));
        }
        inner.get(service, account)
    });

    run_migrations(&h.sw);

    assert!(
        !h.sw
            .credentials_dir
            .join(format!(".creds-1-{EMAIL}.enc"))
            .exists()
    );
    assert!(!applied(&h).contains(&"macos_keyring_to_security".to_owned()));
}

#[test]
fn runner_marks_applied_and_stops_reading_the_legacy_service() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");

    run_migrations(&h.sw);
    assert!(applied(&h).contains(&"macos_keyring_to_security".to_owned()));
    assert_eq!(spy.legacy_reads(), [LEGACY_USER]);

    spy.reset();
    run_migrations(&h.sw);
    assert!(spy.legacy_reads().is_empty());
}

// -- waiting for the Keychain permission window -------------------------------

fn three_accounts() -> Value {
    json!({"1": {"email": EMAIL}, "2": {"email": EMAIL_B}, "3": {"email": EMAIL_C}})
}

#[test]
fn person_at_terminal_gets_one_notice_and_the_long_wait() {
    let (mut h, spy) = make(Platform::MacOs);
    interactive(&mut h);
    seed_sequence(&h, json!({"1": {"email": EMAIL}, "2": {"email": EMAIL_B}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "one");
    spy.seed(KEYRING_SERVICE, LEGACY_USER_B, "two");

    assert!(migrate(&h).unwrap());

    assert_eq!(spy.legacy_waits(), [Some(PROMPT_WAIT); 2]);
    assert_eq!(h.stderr().matches("Always Allow").count(), 1);
    assert_eq!(backup(&h, "1", EMAIL), "one");
    assert_eq!(backup(&h, "2", EMAIL_B), "two");
}

#[test]
fn other_callers_keep_the_default_bound_and_get_no_notice() {
    let (h, spy) = make(Platform::MacOs);
    assert!(!h.sw.interactive);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");

    assert!(migrate(&h).unwrap());

    assert_eq!(spy.legacy_reads(), [LEGACY_USER]);
    assert_eq!(spy.legacy_waits(), [None]);
    assert!(!h.stderr().contains("Always Allow"));
}

#[test]
fn no_legacy_item_means_no_notice_and_no_long_wait() {
    let (mut h, spy) = make(Platform::MacOs);
    interactive(&mut h);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));

    assert!(migrate(&h).unwrap());

    assert_eq!(spy.legacy_reads(), [LEGACY_USER, LEGACY_NONE_USER]);
    assert_eq!(spy.legacy_waits(), [None, None]);
    assert!(!h.stderr().contains("Always Allow"));
}

#[test]
fn failed_lookup_still_reads_and_migrates_the_item() {
    // `exists` answers false for a failed lookup too, so it only picks the
    // bound: the read decides whether the item is absent.
    let (mut h, spy) = make(Platform::MacOs);
    interactive(&mut h);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");
    spy.exists_fails.store(true, Ordering::SeqCst);

    assert!(migrate(&h).unwrap());

    assert_eq!(spy.legacy_waits(), [None]);
    assert_eq!(backup(&h, "1", EMAIL), "sekret");
}

#[test]
fn unanswered_prompt_ends_the_attempt_and_keeps_earlier_work() {
    let (mut h, spy) = make(Platform::MacOs);
    interactive(&mut h);
    seed_sequence(&h, three_accounts());
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "one");
    spy.seed(KEYRING_SERVICE, LEGACY_USER_B, "two");
    spy.seed(KEYRING_SERVICE, LEGACY_USER_C, "three");
    spy.answer(|inner, service, account, _| {
        if (service, account) == (KEYRING_SERVICE, LEGACY_USER_B) {
            return Err(Error::KeychainTimeout("timed out".into()));
        }
        inner.get(service, account)
    });

    let msg = incomplete(migrate(&h));
    assert!(
        msg.starts_with("2 account") && msg.contains("cswap list"),
        "{msg}"
    );

    // The third account is never read: no second window, no second wait.
    assert_eq!(spy.legacy_reads(), [LEGACY_USER, LEGACY_USER_B]);
    spy.heal();
    assert_eq!(backup(&h, "1", EMAIL), "one");
    assert_eq!(spy.stored(KEYRING_SERVICE, LEGACY_USER), None);
    assert_eq!(
        spy.stored(KEYRING_SERVICE, LEGACY_USER_B).as_deref(),
        Some("two")
    );
    assert_eq!(
        spy.stored(KEYRING_SERVICE, LEGACY_USER_C).as_deref(),
        Some("three")
    );
}

#[test]
fn unanswered_prompt_leaves_the_migration_unmarked() {
    let (mut h, spy) = make(Platform::MacOs);
    interactive(&mut h);
    seed_sequence(&h, json!({"1": {"email": EMAIL}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "sekret");
    spy.answer(|inner, service, account, _| {
        if service == KEYRING_SERVICE {
            return Err(Error::KeychainTimeout("timed out".into()));
        }
        inner.get(service, account)
    });

    run_migrations(&h.sw);

    assert!(!applied(&h).contains(&"macos_keyring_to_security".to_owned()));
    assert_eq!(
        spy.stored(KEYRING_SERVICE, LEGACY_USER).as_deref(),
        Some("sekret")
    );
}

#[test]
fn denied_prompt_moves_on_to_the_next_account() {
    // Only a timeout ends the attempt: a refusal returns at once, so the next
    // account is still tried, and the message names no window to approve.
    let (mut h, spy) = make(Platform::MacOs);
    interactive(&mut h);
    seed_sequence(&h, json!({"1": {"email": EMAIL}, "2": {"email": EMAIL_B}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "one");
    spy.seed(KEYRING_SERVICE, LEGACY_USER_B, "two");
    spy.answer(|inner, service, account, _| {
        if (service, account) == (KEYRING_SERVICE, LEGACY_USER) {
            return Err(Error::Keychain("denied".into()));
        }
        inner.get(service, account)
    });

    let msg = incomplete(migrate(&h));
    assert!(!msg.contains("cswap list"));
    spy.heal();
    assert_eq!(backup(&h, "2", EMAIL_B), "two");
}

#[test]
fn timeout_without_a_person_still_tries_every_account() {
    let (h, spy) = make(Platform::MacOs);
    seed_sequence(&h, json!({"1": {"email": EMAIL}, "2": {"email": EMAIL_B}}));
    spy.seed(KEYRING_SERVICE, LEGACY_USER, "one");
    spy.seed(KEYRING_SERVICE, LEGACY_USER_B, "two");
    spy.answer(|inner, service, account, _| {
        if service == KEYRING_SERVICE {
            return Err(Error::KeychainTimeout("timed out".into()));
        }
        inner.get(service, account)
    });

    let msg = incomplete(migrate(&h));
    assert!(
        msg.starts_with("2 account") && msg.contains("cswap list"),
        "{msg}"
    );
    assert_eq!(spy.legacy_reads(), [LEGACY_USER, LEGACY_USER_B]);
}
