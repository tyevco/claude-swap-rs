//! Ports `tests/test_credentials.py` and the store-level parts of
//! `tests/test_macos_keychain_contract.py` (the switcher-level sentinel tests
//! and the real-Keychain CI layer stay with the switcher port), plus the
//! backup, `.prev`, stash and managed-key behaviour.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::backup::b64_encode;
use super::*;
use crate::clock::{Clock, FakeClock};
use crate::keychain::Keychain;
use crate::paths::credentials_path;
use crate::{Env, Error, Platform};

const USER: &str = "tester";

fn oauth(tag: &str) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": format!("sk-{tag}"),
        "refreshToken": format!("rt-{tag}"),
        "expiresAt": 9999999999000u64,
    }}))
}

type Pred = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// An in-memory Keychain that records every call and fails on demand.
#[derive(Default)]
struct FakeKeychain {
    data: Mutex<BTreeMap<(String, String), String>>,
    calls: Mutex<Vec<String>>,
    fail_get: Mutex<Option<Pred>>,
    /// Every get answers this, whatever is stored.
    get_override: Mutex<Option<String>>,
    fail_set: AtomicBool,
    fail_delete: AtomicBool,
}

impl FakeKeychain {
    fn put(&self, service: &str, value: &str) {
        self.data
            .lock()
            .unwrap()
            .insert((service.into(), USER.into()), value.into());
    }
    fn put_backup(&self, account: &str, value: &str) {
        self.data
            .lock()
            .unwrap()
            .insert((SECURITY_SERVICE.into(), account.into()), value.into());
    }
    fn item(&self, service: &str) -> Option<String> {
        self.data
            .lock()
            .unwrap()
            .get(&(service.to_owned(), USER.to_owned()))
            .cloned()
    }
    fn backup_item(&self, account: &str) -> Option<String> {
        self.data
            .lock()
            .unwrap()
            .get(&(SECURITY_SERVICE.to_owned(), account.to_owned()))
            .cloned()
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }
    /// Services of every `get`, in order.
    fn seen(&self) -> Vec<String> {
        self.calls()
            .iter()
            .filter_map(|c| c.strip_prefix("get "))
            .map(|c| c.rsplit_once(' ').unwrap().0.to_owned())
            .collect()
    }
    fn fail_gets(&self, pred: impl Fn(&str) -> bool + Send + Sync + 'static) {
        *self.fail_get.lock().unwrap() = Some(Box::new(pred));
    }
    fn heal_gets(&self) {
        *self.fail_get.lock().unwrap() = None;
    }
    fn answer_every_get(&self, value: &str) {
        self.heal_gets();
        *self.get_override.lock().unwrap() = Some(value.into());
    }
    fn lock_everything(&self) {
        self.fail_gets(|_| true);
        self.fail_set.store(true, Ordering::SeqCst);
        self.fail_delete.store(true, Ordering::SeqCst);
    }
}

impl Keychain for FakeKeychain {
    fn get(&self, service: &str, account: &str) -> crate::Result<Option<String>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("get {service} {account}"));
        if self
            .fail_get
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| p(service))
        {
            return Err(Error::Keychain("locked".into()));
        }
        if let Some(v) = self.get_override.lock().unwrap().clone() {
            return Ok(Some(v));
        }
        Ok(self
            .data
            .lock()
            .unwrap()
            .get(&(service.into(), account.into()))
            .cloned())
    }
    fn exists(&self, service: &str, account: &str) -> bool {
        self.data
            .lock()
            .unwrap()
            .contains_key(&(service.into(), account.into()))
    }
    fn set(&self, service: &str, account: &str, value: &str) -> crate::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("set {service} {account}"));
        if self.fail_set.load(Ordering::SeqCst) {
            return Err(Error::Keychain("write denied".into()));
        }
        self.data
            .lock()
            .unwrap()
            .insert((service.into(), account.into()), value.into());
        Ok(())
    }
    fn delete(&self, service: &str, account: &str) -> crate::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("delete {service} {account}"));
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err(Error::Keychain("delete denied".into()));
        }
        self.data
            .lock()
            .unwrap()
            .remove(&(service.into(), account.into()));
        Ok(())
    }
}

struct Fx {
    tmp: tempfile::TempDir,
    env: Env,
    kc: Arc<FakeKeychain>,
    clock: Arc<FakeClock>,
}

fn fx(platform: Platform) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let kc = Arc::new(FakeKeychain::default());
    let clock = Arc::new(FakeClock::new());
    let env = Env::sandbox(tmp.path(), platform)
        .with_keychain(kc.clone())
        .with_clock(clock.clone())
        .with_var("USER", USER);
    Fx {
        tmp,
        env,
        kc,
        clock,
    }
}

fn mac() -> Fx {
    fx(Platform::MacOs)
}

impl Fx {
    fn root(&self) -> &Path {
        self.tmp.path()
    }
    fn set_var(&mut self, name: &str, value: impl Into<std::ffi::OsString>) {
        self.env = self.env.clone().with_var(name, value);
    }
    /// A profile directory under the temp root, exported as `CLAUDE_CONFIG_DIR`.
    fn custom_profile(&mut self) -> (PathBuf, String) {
        let dir = self.root().join("custom-profile");
        std::fs::create_dir_all(&dir).unwrap();
        self.set_var("CLAUDE_CONFIG_DIR", &dir);
        let hashed = keychain_service_name(dir.to_str().unwrap());
        (dir, hashed)
    }
    /// `CLAUDE_CONFIG_DIR` naming the default profile explicitly.
    fn explicit_default(&mut self) -> (PathBuf, String) {
        let dir = self.env.home.join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        self.set_var("CLAUDE_CONFIG_DIR", &dir);
        let hashed = keychain_service_name(dir.to_str().unwrap());
        (dir, hashed)
    }
    fn store(&self) -> CredentialStore {
        CredentialStore::new(
            self.env.clone(),
            BackupLayout::under(&self.root().join("backups")),
        )
    }
    fn cred_file(&self) -> PathBuf {
        credentials_path(&self.env)
    }
    fn write_cred_file(&self, text: &str) {
        let p = self.cred_file();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

fn set_usable(store: &CredentialStore, v: Option<bool>) {
    store.state().usable = v;
}

// ---------------------------------------------------------------------------
// test_credentials.py: the active read stays on one profile
// ---------------------------------------------------------------------------

#[test]
fn custom_config_dir_does_not_return_the_default_keychain_item() {
    let mut f = mac();
    f.custom_profile();
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    f.kc.put(CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE, "sk-ant-api-default");
    let result = f.store().read_active_credentials();
    let seen = f.kc.seen();
    assert!(
        !seen.iter().any(|s| s == CLAUDE_CODE_KEYCHAIN_SERVICE),
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|s| s == CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE),
        "{seen:?}"
    );
    assert_eq!(result.value.as_deref(), Some(""));
}

#[test]
fn custom_config_dir_reads_its_own_hashed_keychain_item() {
    let mut f = mac();
    let (_dir, hashed) = f.custom_profile();
    f.kc.put(&hashed, &oauth("custom"));
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    let result = f.store().read_active_credentials();
    assert_eq!(result.value, Some(oauth("custom")));
    assert_eq!(f.kc.seen(), vec![hashed]);
}

#[test]
fn custom_config_dir_falls_back_to_its_own_credentials_file() {
    let mut f = mac();
    let (dir, _) = f.custom_profile();
    std::fs::write(dir.join(".credentials.json"), oauth("custom")).unwrap();
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    assert_eq!(f.store().read_credentials(), Some(oauth("custom")));
    assert!(
        !f.kc
            .seen()
            .iter()
            .any(|s| s == CLAUDE_CODE_KEYCHAIN_SERVICE)
    );
}

#[test]
fn default_profile_still_reads_the_unsuffixed_item() {
    let f = mac();
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    assert_eq!(f.store().read_credentials(), Some(oauth("default")));
    assert_eq!(f.kc.seen(), vec![CLAUDE_CODE_KEYCHAIN_SERVICE]);
}

#[test]
fn config_dir_equal_to_the_default_falls_back_to_the_unsuffixed_item() {
    let mut f = mac();
    let (_dir, hashed) = f.explicit_default();
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    assert_eq!(f.store().read_credentials(), Some(oauth("default")));
    assert_eq!(
        f.kc.seen(),
        vec![
            hashed,
            CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE.to_owned(),
            CLAUDE_CODE_KEYCHAIN_SERVICE.to_owned()
        ]
    );
}

#[test]
fn secure_storage_defined_and_empty_selects_the_default_store() {
    let mut f = mac();
    f.custom_profile();
    f.set_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", "");
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    assert_eq!(f.store().read_credentials(), Some(oauth("default")));
    assert_eq!(f.kc.seen(), vec![CLAUDE_CODE_KEYCHAIN_SERVICE]);
}

#[test]
fn secure_storage_defined_and_set_selects_that_stores_hashed_item() {
    let mut f = mac();
    let (_dir, custom_hashed) = f.custom_profile();
    let secure = f.root().join("secure-profile");
    std::fs::create_dir_all(&secure).unwrap();
    f.set_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", &secure);
    let secure_hashed = keychain_service_name(secure.to_str().unwrap());
    f.kc.put(&secure_hashed, &oauth("secure"));
    f.kc.put(&custom_hashed, &oauth("custom"));
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    assert_eq!(f.store().read_credentials(), Some(oauth("secure")));
    assert_eq!(f.kc.seen(), vec![secure_hashed]);
}

// ---------------------------------------------------------------------------
// test_credentials.py: the active write stays on one profile (#206)
// ---------------------------------------------------------------------------

#[test]
fn a_write_round_trips_through_the_read_under_a_custom_profile() {
    let mut f = mac();
    let (_dir, hashed) = f.custom_profile();
    f.kc.put(&hashed, &oauth("custom"));
    let store = f.store();
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(store.read_credentials(), Some(oauth("target")));
}

#[test]
fn a_write_under_a_custom_profile_leaves_the_default_login_alone() {
    let mut f = mac();
    let (_dir, hashed) = f.custom_profile();
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    f.kc.put(&hashed, &oauth("custom"));
    f.store().write_credentials(&oauth("target")).unwrap();
    assert_eq!(
        f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE),
        Some(oauth("default"))
    );
}

#[test]
fn a_custom_profile_gets_a_seed_file_with_no_item_shadowing_it() {
    let mut f = mac();
    let (dir, hashed) = f.custom_profile();
    f.kc.put(&hashed, &oauth("custom"));
    let store = f.store();
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join(".credentials.json")).unwrap(),
        oauth("target")
    );
    assert_eq!(f.kc.item(&hashed), None);
    assert_eq!(store.last_active_backend(), Some(ActiveBackend::File));
}

#[test]
fn config_dir_equal_to_the_default_does_not_write_the_unsuffixed_item() {
    let mut f = mac();
    let (_dir, hashed) = f.explicit_default();
    f.kc.put(&hashed, &oauth("default"));
    let store = f.store();
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(store.read_credentials(), Some(oauth("target")));
    assert_eq!(f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE), None);
}

#[test]
fn the_default_profile_still_writes_the_unsuffixed_item() {
    let f = mac();
    std::fs::create_dir_all(f.env.home.join(".claude")).unwrap();
    let store = f.store();
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(
        f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE),
        Some(oauth("target"))
    );
    assert_eq!(store.last_active_backend(), Some(ActiveBackend::Keychain));
    assert!(!f.cred_file().exists());
}

#[test]
fn the_same_store_follows_claudes_rotation_after_the_write() {
    let mut f = mac();
    let (_dir, hashed) = f.custom_profile();
    f.kc.put(&hashed, &oauth("custom"));
    let store = f.store();
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(store.read_credentials(), Some(oauth("target")));
    f.kc.put(&hashed, &oauth("rotated"));
    assert_eq!(store.read_credentials(), Some(oauth("rotated")));
}

#[test]
fn a_clean_custom_profile_write_keeps_backups_in_the_keychain() {
    let mut f = mac();
    let (_dir, hashed) = f.custom_profile();
    f.kc.put(&hashed, &oauth("custom"));
    let store = f.store();
    store.write_credentials(&oauth("target")).unwrap();
    assert!(store.use_keychain());
    assert!(!store.uses_file_backup_backend());
    assert_eq!(store.state().residual_verdict, None);
}

#[test]
fn a_failed_delete_under_a_custom_profile_still_pins_file_mode() {
    let mut f = mac();
    let (_dir, hashed) = f.custom_profile();
    f.kc.put(&hashed, &oauth("custom"));
    f.kc.fail_delete.store(true, Ordering::SeqCst);
    let store = f.store();
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(f.kc.item(&hashed), Some(oauth("custom")));
    assert!(!store.use_keychain());
    assert_eq!(store.state().residual_verdict, Some(false));
    let active = store.read_active_credentials();
    assert_eq!(active.value, Some(oauth("target")));
    assert!(active.degraded);
}

#[test]
fn a_secure_storage_override_gets_the_seed_claude_reads() {
    let mut f = mac();
    let (custom, custom_hashed) = f.custom_profile();
    let secure = f.root().join("secure-profile");
    std::fs::create_dir_all(&secure).unwrap();
    f.set_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", &secure);
    let secure_hashed = keychain_service_name(secure.to_str().unwrap());
    f.kc.put(&secure_hashed, &oauth("secure"));
    f.kc.put(&custom_hashed, &oauth("custom"));
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    let store = f.store();
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(
        std::fs::read_to_string(secure.join(".credentials.json")).unwrap(),
        oauth("target")
    );
    assert!(!custom.join(".credentials.json").exists());
    assert_eq!(f.kc.item(&secure_hashed), None);
    assert_eq!(f.kc.item(&custom_hashed), Some(oauth("custom")));
    assert_eq!(
        f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE),
        Some(oauth("default"))
    );
    assert_eq!(store.read_credentials(), Some(oauth("target")));
}

// ---------------------------------------------------------------------------
// test_credentials.py: an explicit default profile keeps the other login
// ---------------------------------------------------------------------------

const API_KEY_K: &str = "sk-ant-api03-kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk";

fn two_logins(f: &mut Fx) -> (PathBuf, String) {
    let (dir, hashed) = f.explicit_default();
    f.kc.put(&hashed, &oauth("custom"));
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("default"));
    (dir, hashed)
}

#[test]
fn an_oauth_switch_leaves_the_other_login_in_place() {
    let mut f = mac();
    let (dir, hashed) = two_logins(&mut f);
    let store = f.store();
    assert_eq!(store.read_credentials(), Some(oauth("custom")));
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(
        f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE),
        Some(oauth("default"))
    );
    assert_eq!(f.kc.item(&hashed), None);
    assert_eq!(
        std::fs::read_to_string(dir.join(".credentials.json")).unwrap(),
        oauth("target")
    );
    assert_eq!(store.read_credentials(), Some(oauth("target")));
}

#[test]
fn a_new_process_reads_the_switched_login_not_the_other_one() {
    let mut f = mac();
    two_logins(&mut f);
    f.store().write_credentials(&oauth("target")).unwrap();
    assert_eq!(f.store().read_credentials(), Some(oauth("target")));
}

#[test]
fn an_api_key_switch_leaves_the_other_login_in_place() {
    let mut f = mac();
    let (dir, hashed) = two_logins(&mut f);
    let store = f.store();
    store.write_credentials(API_KEY_K).unwrap();
    assert_eq!(
        f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE),
        Some(oauth("default"))
    );
    assert_eq!(f.kc.item(&hashed), None);
    assert!(!dir.join(".credentials.json").exists());
    assert_eq!(store.read_credentials().as_deref(), Some(API_KEY_K));
    assert_eq!(f.store().read_credentials().as_deref(), Some(API_KEY_K));
}

#[test]
fn a_login_only_in_the_unsuffixed_item_is_still_read_and_kept() {
    let mut f = mac();
    let (_dir, hashed) = two_logins(&mut f);
    f.kc.data.lock().unwrap().remove(&(hashed, USER.into()));
    let store = f.store();
    assert_eq!(store.read_credentials(), Some(oauth("default")));
    store.write_credentials(&oauth("target")).unwrap();
    assert_eq!(
        f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE),
        Some(oauth("default"))
    );
    assert_eq!(store.read_credentials(), Some(oauth("target")));
    assert_eq!(f.store().read_credentials(), Some(oauth("target")));
}

#[test]
fn a_failed_key_lookup_does_not_report_an_empty_login() {
    let mut f = mac();
    let (_dir, hashed) = two_logins(&mut f);
    f.kc.data.lock().unwrap().remove(&(hashed, USER.into()));
    f.kc.fail_gets(|s| s == CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE);
    let active = f.store().read_active_credentials();
    assert_eq!(active.value.as_deref(), Some(""));
    assert!(active.keychain_unavailable);
    assert!(active.degraded);
}

// ---------------------------------------------------------------------------
// test_macos_keychain_contract.py: backup call shapes
// ---------------------------------------------------------------------------

#[test]
fn read_account_credentials_uses_security_service() {
    let f = mac();
    f.kc.put_backup("account-1-user@example.com", "fake-token");
    let v = f
        .store()
        .read_account_credentials("1", "user@example.com", false);
    assert_eq!(v, "fake-token");
    assert_eq!(
        f.kc.calls(),
        vec!["get claude-swap account-1-user@example.com"]
    );
}

#[test]
fn write_account_credentials_uses_security_service() {
    let f = mac();
    f.store()
        .write_account_credentials("2", "alice@example.com", "secret-token")
        .unwrap();
    let sets: Vec<_> =
        f.kc.calls()
            .into_iter()
            .filter(|c| c.starts_with("set"))
            .collect();
    assert_eq!(sets, vec!["set claude-swap account-2-alice@example.com"]);
    assert_eq!(
        f.kc.backup_item("account-2-alice@example.com").as_deref(),
        Some("secret-token")
    );
}

#[test]
fn write_retains_prev_generation_in_keychain_not_a_file() {
    let f = mac();
    f.kc.put_backup("account-2-alice@example.com", "old-generation");
    let store = f.store();
    store
        .write_account_credentials("2", "alice@example.com", "secret-token")
        .unwrap();
    let sets: Vec<_> =
        f.kc.calls()
            .into_iter()
            .filter(|c| c.starts_with("set"))
            .collect();
    assert_eq!(
        sets,
        vec![
            "set claude-swap account-2-alice@example.com.prev",
            "set claude-swap account-2-alice@example.com"
        ]
    );
    assert_eq!(
        f.kc.backup_item("account-2-alice@example.com.prev")
            .as_deref(),
        Some("old-generation")
    );
    assert!(!store.prev_backup_path("2", "alice@example.com").exists());
    assert_eq!(
        store.read_previous_backup("2", "alice@example.com"),
        "old-generation"
    );
}

#[test]
fn delete_account_credentials_uses_security_service() {
    let f = mac();
    f.store().delete_account_credentials("3", "bob@example.com");
    let deletes: Vec<_> =
        f.kc.calls()
            .into_iter()
            .filter(|c| c.starts_with("delete"))
            .collect();
    assert_eq!(
        deletes,
        vec![
            "delete claude-swap account-3-bob@example.com",
            "delete claude-swap account-3-bob@example.com.prev",
            "delete claude-swap account-None-bob@example.com",
            "delete claude-swap account-None-bob@example.com.prev",
        ]
    );
}

// ---------------------------------------------------------------------------
// test_macos_keychain_contract.py: our own file mode is not a Keychain failure
// ---------------------------------------------------------------------------

#[test]
fn an_empty_backup_stays_empty_after_our_own_file_mode_write() {
    let f = mac();
    let store = f.store();
    store.pin_file_mode(true);
    assert_eq!(
        store.read_account_credentials_ex("9", "x@e.com", false),
        (String::new(), false)
    );
}

#[test]
fn a_write_fallback_does_not_certify_an_unread_backup() {
    let f = mac();
    let store = f.store();
    set_usable(&store, Some(true));
    f.kc.lock_everything();
    assert_eq!(
        store.read_account_credentials_ex("3", "c@e.com", false),
        (String::new(), true)
    );
    store.write_oauth_credentials(&oauth("fb")).unwrap();
    assert!(store.state().file_mode_is_ours, "premise: the write pinned");
    let (_v, unreadable) = store.read_account_credentials_ex("3", "c@e.com", false);
    assert!(unreadable);
}

#[test]
fn a_write_fallback_does_not_certify_the_active_read_either() {
    let f = mac();
    let store = f.store();
    set_usable(&store, Some(true));
    f.kc.lock_everything();
    assert!(store.read_active_credentials().degraded, "premise");
    store.write_oauth_credentials(&oauth("x")).unwrap();
    assert!(store.state().file_mode_is_ours, "premise: the write pinned");
    assert!(store.read_active_credentials().degraded);
}

#[test]
fn a_real_keychain_failure_still_reports_unreadable() {
    let f = mac();
    f.kc.fail_gets(|_| true);
    let (_v, unreadable) = f.store().read_account_credentials_ex("9", "x@e.com", false);
    assert!(unreadable);
}

#[test]
fn a_stale_failure_flag_does_not_condemn_a_working_read() {
    let f = mac();
    let store = f.store();
    set_usable(&store, Some(false));
    let (_v, unreadable) = store.read_account_credentials_ex("9", "x@e.com", false);
    assert!(!unreadable);
}

#[test]
fn a_recovered_keychain_is_not_condemned_by_the_previous_read() {
    let f = mac();
    let store = f.store();
    f.kc.fail_gets(|_| true);
    assert_eq!(
        store.read_account_credentials_ex("9", "x@e.com", false),
        (String::new(), true)
    );
    f.kc.heal_gets();
    f.clock
        .advance(KEYCHAIN_RECHECK_COOLDOWN + Duration::from_secs(1));
    let (_v, unreadable) = store.read_account_credentials_ex("9", "x@e.com", false);
    assert!(!unreadable, "the previous read's failure outlived it");
}

fn recover_then_pin(residual_cleared: bool) {
    let f = mac();
    let store = f.store();
    set_usable(&store, Some(true));
    f.kc.fail_gets(|_| true);
    assert!(store.kc_call(|k| k.get("svc", "acct")).is_err());
    assert!(store.keychain_unreadable(), "premise: inside the cooldown");
    f.kc.heal_gets();
    f.clock
        .advance(KEYCHAIN_RECHECK_COOLDOWN + Duration::from_secs(1));
    assert!(!store.keychain_unreadable(), "premise: cooldown lapsed");
    store.kc_call(|k| k.get("svc", "acct")).unwrap();
    store.pin_file_mode(residual_cleared);
    assert!(
        !store.keychain_unreadable(),
        "the failure latched through the pin (residual_cleared={residual_cleared})"
    );
}

#[test]
fn a_recovered_keychain_does_not_latch_through_a_later_pin() {
    recover_then_pin(true);
}

#[test]
fn a_recovered_keychain_does_not_latch_through_an_unverified_pin() {
    recover_then_pin(false);
}

#[test]
fn an_idle_backup_read_does_not_erase_the_active_verdict() {
    let f = mac();
    let store = f.store();
    set_usable(&store, Some(true));
    f.kc.fail_gets(|s| s.contains("credentials"));
    assert!(store.read_active_credentials().degraded, "premise");
    store.read_account_credentials("3", "c@example.com", false);
    assert!(store.read_active_credentials().degraded);
}

#[test]
fn the_active_verdict_survives_a_pin_only_when_it_is_true() {
    let f = mac();
    let store = f.store();
    // 1. nothing ever failed
    set_usable(&store, Some(true));
    store.read_active_credentials();
    store.pin_file_mode(true);
    assert!(!store.state().active_read_failed);
    assert!(!store.read_active_credentials().degraded);

    // 2. a failure the cooldown healed
    set_usable(&store, Some(true));
    store.state().active_read_failed = false;
    f.kc.fail_gets(|_| true);
    store.read_active_credentials();
    assert!(store.state().active_read_failed, "premise: it failed");
    f.kc.heal_gets();
    f.clock
        .advance(KEYCHAIN_RECHECK_COOLDOWN + Duration::from_secs(1));
    store.read_active_credentials();
    assert!(!store.state().active_read_failed, "premise: healed");
    store.pin_file_mode(true);
    assert!(!store.state().active_read_failed);
    assert!(!store.read_active_credentials().degraded);
}

#[test]
fn a_verified_clear_ends_the_degraded_verdict() {
    let f = mac();
    let store = f.store();
    set_usable(&store, Some(true));
    f.kc.fail_gets(|_| true);
    assert!(
        store.read_active_credentials().degraded,
        "premise: it failed"
    );
    f.kc.heal_gets();
    let cleared = store.delete_active_keychain_entry();
    assert!(cleared, "premise: the residual is provably gone");
    store.pin_file_mode(cleared);
    assert!(!store.read_active_credentials().degraded);
}

#[test]
fn a_verified_clear_does_not_mask_a_later_failure() {
    let f = mac();
    let store = f.store();
    set_usable(&store, Some(true));
    store.pin_file_mode(store.delete_active_keychain_entry());
    assert!(!store.read_active_credentials().degraded, "premise");
    f.kc.fail_gets(|_| true);
    store.read_account_credentials("9", "i@e.com", false); // re-arms the cooldown
    f.clock
        .advance(KEYCHAIN_RECHECK_COOLDOWN + Duration::from_secs(1));
    assert!(
        store.read_active_credentials().degraded,
        "premise: the active read failed"
    );
    assert!(store.read_active_credentials().degraded);
}

#[test]
fn a_failed_clear_survives_an_unrelated_success() {
    let f = mac();
    let store = f.store();
    set_usable(&store, Some(true));
    f.kc.fail_set.store(true, Ordering::SeqCst);
    assert!(store.kc_call(|k| k.set("svc", "acct", "v")).is_err());
    assert!(
        !store.state().active_read_failed,
        "premise: no read ever failed"
    );
    f.kc.fail_delete.store(true, Ordering::SeqCst);
    let cleared = store.delete_active_keychain_entry();
    assert!(!cleared, "premise: the residual may survive");
    store.pin_file_mode(cleared);
    assert!(store.read_active_credentials().degraded, "premise");
    f.kc.answer_every_get("sibling-token");
    assert_eq!(
        store.read_account_credentials("9", "i@e.com", false),
        "sibling-token"
    );
    assert!(store.read_active_credentials().degraded);
}

#[test]
fn a_lapsed_cooldown_clears_the_unreadable_verdict() {
    let f = mac();
    let store = f.store();
    assert!(
        store
            .kc_call(|_| -> crate::Result<()> { Err(Error::Keychain("denied".into())) })
            .is_err()
    );
    assert!(store.keychain_unreadable(), "inside the cooldown");
    f.clock
        .advance(KEYCHAIN_RECHECK_COOLDOWN + Duration::from_secs(1));
    assert!(!store.keychain_unreadable(), "cooldown lapsed — re-probe");
}

#[test]
fn off_macos_there_is_no_keychain_to_be_unreadable() {
    let f = fx(Platform::Linux);
    let store = f.store();
    set_usable(&store, Some(false));
    store.state().op_failed = true;
    assert!(!store.keychain_unreadable());
}

// ---------------------------------------------------------------------------
// test_macos_keychain_contract.py: a pinned file mode ends with its file
// ---------------------------------------------------------------------------

fn pin_through_a_failed_write(f: &Fx, store: &CredentialStore, delete_ok: bool) {
    f.kc.fail_set.store(true, Ordering::SeqCst);
    f.kc.fail_delete.store(!delete_ok, Ordering::SeqCst);
    set_usable(store, Some(true));
    store
        .write_oauth_credentials("written-by-the-fallback")
        .unwrap();
    assert!(!store.use_keychain(), "premise: the write pinned file mode");
}

#[test]
fn the_keychain_is_read_again_once_our_file_is_gone() {
    for delete_ok in [true, false] {
        let f = mac();
        let store = f.store();
        pin_through_a_failed_write(&f, &store, delete_ok);
        assert_eq!(
            store.read_credentials().as_deref(),
            Some("written-by-the-fallback")
        );
        std::fs::remove_file(f.cred_file()).unwrap();
        f.kc.answer_every_get("rotated-by-claude");
        let active = store.read_active_credentials();
        assert_eq!(
            active.value.as_deref(),
            Some("rotated-by-claude"),
            "delete_ok={delete_ok}"
        );
        assert!(!active.degraded);
        assert!(store.use_keychain());
    }
}

#[test]
fn the_pin_holds_while_our_file_is_there() {
    for delete_ok in [true, false] {
        let f = mac();
        let store = f.store();
        pin_through_a_failed_write(&f, &store, delete_ok);
        f.kc.answer_every_get("stale-residual");
        assert_eq!(
            store.read_credentials().as_deref(),
            Some("written-by-the-fallback")
        );
        assert!(!store.use_keychain());
    }
}

#[test]
fn a_still_unreadable_keychain_reads_as_unavailable_not_empty() {
    let f = mac();
    let store = f.store();
    pin_through_a_failed_write(&f, &store, false);
    std::fs::remove_file(f.cred_file()).unwrap();
    f.kc.fail_gets(|_| true);
    let active = store.read_active_credentials();
    assert_eq!(active.value.as_deref(), Some(""));
    assert!(active.keychain_unavailable);
}

#[test]
fn an_empty_file_lifts_the_pin_like_a_missing_one() {
    let f = mac();
    let store = f.store();
    pin_through_a_failed_write(&f, &store, true);
    std::fs::write(f.cred_file(), "").unwrap();
    f.kc.answer_every_get("rotated-by-claude");
    assert_eq!(
        store.read_credentials().as_deref(),
        Some("rotated-by-claude")
    );
}

#[test]
fn a_managed_key_repin_is_not_lifted_by_a_stale_oauth_flag() {
    let f = mac();
    let store = f.store();
    pin_through_a_failed_write(&f, &store, true);
    store
        .write_managed_credentials(&format!("sk-ant-api03-{}", "f".repeat(40)))
        .unwrap();
    assert!(!f.cred_file().exists(), "premise: we removed it");
    f.kc.answer_every_get(&format!("sk-ant-api03-{}", "s".repeat(40)));
    store.read_active_credentials();
    assert!(!store.use_keychain());
}

#[test]
fn our_own_oauth_clear_does_not_lift_the_pin() {
    let f = mac();
    let store = f.store();
    pin_through_a_failed_write(&f, &store, false);
    store.clear_oauth_credential();
    f.kc.answer_every_get("residual");
    store.read_active_credentials();
    assert!(!store.use_keychain());
}

#[test]
fn any_later_pin_disarms_the_lift() {
    let f = mac();
    let store = f.store();
    pin_through_a_failed_write(&f, &store, true);
    store.pin_file_mode(false);
    std::fs::remove_file(f.cred_file()).unwrap();
    f.kc.answer_every_get("residual");
    store.read_active_credentials();
    assert!(!store.use_keychain());
}

// ---------------------------------------------------------------------------
// Active read order, retry and write routing
// ---------------------------------------------------------------------------

#[test]
fn the_active_read_retries_once_after_the_delay_then_falls_back() {
    let f = mac();
    f.kc.fail_gets(|_| true);
    f.write_cred_file(&oauth("file"));
    let t0 = f.clock.now();
    let active = f.store().read_active_credentials();
    assert_eq!(active.value, Some(oauth("file")));
    assert!(!active.keychain_unavailable);
    assert!(
        active.degraded,
        "a failed Keychain read leaves the file possibly stale"
    );
    assert_eq!(f.kc.seen(), vec![CLAUDE_CODE_KEYCHAIN_SERVICE; 2]);
    assert_eq!(
        f.clock.now().duration_since(t0).unwrap(),
        ACTIVE_READ_RETRY_DELAY
    );
}

#[test]
fn a_missing_item_is_not_retried() {
    let f = mac();
    let active = f.store().read_active_credentials();
    assert_eq!(active.value.as_deref(), Some(""));
    assert!(!active.keychain_unavailable && !active.degraded);
    assert_eq!(
        f.kc.seen(),
        vec![
            CLAUDE_CODE_KEYCHAIN_SERVICE,
            CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE
        ]
    );
}

#[test]
fn oauth_file_wins_over_a_managed_key() {
    let f = mac();
    f.write_cred_file(&oauth("file"));
    f.kc.put(CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE, API_KEY_K);
    assert_eq!(f.store().read_credentials(), Some(oauth("file")));
}

#[test]
fn an_unreadable_credentials_file_reads_as_none() {
    let f = fx(Platform::Linux);
    std::fs::create_dir_all(f.cred_file()).unwrap(); // a directory, not a file
    assert_eq!(f.store().read_active_credentials().value, None);
}

#[test]
fn off_macos_the_active_write_goes_to_the_file_only() {
    let f = fx(Platform::Linux);
    let store = f.store();
    store.write_credentials(&oauth("t")).unwrap();
    assert_eq!(std::fs::read_to_string(f.cred_file()).unwrap(), oauth("t"));
    assert!(f.kc.calls().is_empty(), "{:?}", f.kc.calls());
    assert_eq!(store.last_active_backend(), Some(ActiveBackend::File));
    assert_eq!(store.read_credentials(), Some(oauth("t")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.cred_file())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn a_keychain_write_rewrites_an_existing_credentials_file_but_never_creates_one() {
    let f = mac();
    f.write_cred_file(&oauth("old"));
    let store = f.store();
    store.write_credentials(&oauth("new")).unwrap();
    assert_eq!(f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE), Some(oauth("new")));
    assert_eq!(
        std::fs::read_to_string(f.cred_file()).unwrap(),
        oauth("new")
    );
    assert_eq!(store.last_active_backend(), Some(ActiveBackend::Keychain));
}

#[test]
fn a_failed_keychain_write_falls_back_to_the_file_and_deletes_the_item() {
    let f = mac();
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("stale"));
    f.kc.fail_set.store(true, Ordering::SeqCst);
    let store = f.store();
    store.write_credentials(&oauth("new")).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.cred_file()).unwrap(),
        oauth("new")
    );
    assert_eq!(f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE), None);
    assert_eq!(store.last_active_backend(), Some(ActiveBackend::File));
    assert_eq!(store.state().residual_verdict, Some(true));
    assert!(!store.use_keychain());
}

// ---------------------------------------------------------------------------
// Managed API keys
// ---------------------------------------------------------------------------

#[test]
fn looks_like_api_key_classifies_by_shape() {
    assert!(looks_like_api_key(Some("sk-ant-api03-abc")));
    assert!(looks_like_api_key(Some("  sk-ant-usr-abc\n")));
    assert!(looks_like_api_key(Some("sk-ant-admin01-abc")));
    assert!(!looks_like_api_key(Some("sk-ant-oat01-abc")));
    assert!(!looks_like_api_key(Some("sk-ant-ort01-abc")));
    assert!(!looks_like_api_key(Some(r#"{"claudeAiOauth": {}}"#)));
    assert!(!looks_like_api_key(Some("sk-other")));
    assert!(!looks_like_api_key(Some("")));
    assert!(!looks_like_api_key(None));
}

#[test]
fn approved_form_is_the_last_twenty_characters() {
    assert_eq!(approved_form(API_KEY_K), &API_KEY_K[API_KEY_K.len() - 20..]);
    assert_eq!(approved_form("  short \n"), "short");
}

fn read_json(p: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[test]
fn an_api_key_write_off_macos_records_approval_and_clears_oauth() {
    let f = fx(Platform::Linux);
    let cfg_path = f.env.home.join(".claude.json");
    std::fs::write(
        &cfg_path,
        r#"{"oauthAccount": {"x": 1}, "primaryApiKey": "old", "projects": {}}"#,
    )
    .unwrap();
    f.write_cred_file(&oauth("old"));
    let store = f.store();
    store
        .write_credentials(&format!("  {API_KEY_K}\n"))
        .unwrap();

    let text = std::fs::read_to_string(&cfg_path).unwrap();
    let cfg: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(cfg["primaryApiKey"], API_KEY_K);
    assert_eq!(
        cfg["customApiKeyResponses"]["approved"],
        json!([approved_form(API_KEY_K)])
    );
    assert_eq!(cfg["customApiKeyResponses"]["rejected"], json!([]));
    let keys: Vec<_> = cfg.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "oauthAccount",
            "primaryApiKey",
            "projects",
            "customApiKeyResponses"
        ]
    );
    assert_eq!(
        text,
        pyjson::dumps_indent2(&cfg),
        "written as json.dumps(indent=2)"
    );
    assert!(!f.cred_file().exists(), "the OAuth axis is cleared");
    assert_eq!(store.read_credentials().as_deref(), Some(API_KEY_K));
    assert_eq!(store.last_active_backend(), Some(ActiveBackend::File));

    // Back to OAuth: the key goes, its approval stays.
    store.write_credentials(&oauth("new")).unwrap();
    let cfg = read_json(&cfg_path);
    assert!(cfg.get("primaryApiKey").is_none());
    assert_eq!(
        cfg["customApiKeyResponses"]["approved"],
        json!([approved_form(API_KEY_K)])
    );
    assert_eq!(store.read_credentials(), Some(oauth("new")));
}

#[test]
fn an_api_key_write_on_macos_keeps_the_key_out_of_the_config() {
    let f = mac();
    let cfg_path = f.env.home.join(".claude.json");
    std::fs::write(&cfg_path, r#"{"primaryApiKey": "old"}"#).unwrap();
    f.kc.put(CLAUDE_CODE_KEYCHAIN_SERVICE, &oauth("old"));
    let store = f.store();
    store.write_credentials(API_KEY_K).unwrap();
    assert_eq!(
        f.kc.item(CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE).as_deref(),
        Some(API_KEY_K)
    );
    assert_eq!(f.kc.item(CLAUDE_CODE_KEYCHAIN_SERVICE), None);
    let cfg = read_json(&cfg_path);
    assert!(cfg.get("primaryApiKey").is_none());
    assert_eq!(
        cfg["customApiKeyResponses"]["approved"],
        json!([approved_form(API_KEY_K)])
    );
    assert_eq!(store.last_active_backend(), Some(ActiveBackend::Keychain));
    assert_eq!(store.read_credentials().as_deref(), Some(API_KEY_K));
}

#[test]
fn an_unreadable_global_config_is_never_overwritten() {
    let f = fx(Platform::Linux);
    let cfg_path = f.env.home.join(".claude.json");
    std::fs::write(&cfg_path, r#"{"oauthAccount": {"x": 1}, "proj"#).unwrap();
    let err = f.store().write_credentials(API_KEY_K).unwrap_err();
    assert!(matches!(err, Error::CredentialWrite(_)), "{err}");
    assert_eq!(
        std::fs::read_to_string(&cfg_path).unwrap(),
        r#"{"oauthAccount": {"x": 1}, "proj"#
    );
}

// ---------------------------------------------------------------------------
// Shared credential fields
// ---------------------------------------------------------------------------

#[test]
fn shared_fields_are_taken_from_the_live_credential() {
    let live = r#"{"claudeAiOauth": {"a": 1}, "mcpOAuth": {"s": 1}, "trustedDeviceToken": "t", "newKey": 1}"#;
    let shared = shared_credential_fields(Some(live)).unwrap();
    assert_eq!(Value::Object(shared), json!({"mcpOAuth": {"s": 1}}));
    assert_eq!(shared_credential_fields(Some(API_KEY_K)), None);
    assert_eq!(shared_credential_fields(Some("not json")), None);
    assert_eq!(shared_credential_fields(None), None);
}

#[test]
fn merge_replaces_shared_keys_wholesale_and_keeps_the_rest() {
    let target = r#"{"claudeAiOauth": {"t": 1}, "mcpOAuth": {"stale": 1}, "pluginSecrets": {"gone": 1}, "trustedDeviceToken": "mine"}"#;
    let mut shared = Map::new();
    shared.insert("mcpOAuth".into(), json!({"live": 1}));
    let out = merge_shared_credential_fields(target, &shared);
    assert_eq!(
        out,
        r#"{"claudeAiOauth": {"t": 1}, "trustedDeviceToken": "mine", "mcpOAuth": {"live": 1}}"#
    );
    // Not a Claude login: verbatim.
    assert_eq!(
        merge_shared_credential_fields(API_KEY_K, &shared),
        API_KEY_K
    );
    assert_eq!(
        merge_shared_credential_fields(r#"{"x": 1}"#, &shared),
        r#"{"x": 1}"#
    );
}

#[test]
fn a_rich_overflow_pointer_keeps_the_targets_own() {
    let target = r#"{"claudeAiOauth": {}, "keychainOverflow": {"slot": 1, "key": "k"}}"#;
    let mut plain = Map::new();
    plain.insert("keychainOverflow".into(), json!({"slot": 2, "key": "live"}));
    assert_eq!(
        merge_shared_credential_fields(target, &plain),
        r#"{"claudeAiOauth": {}, "keychainOverflow": {"slot": 2, "key": "live"}}"#
    );
    let mut rich = Map::new();
    rich.insert(
        "keychainOverflow".into(),
        json!({"slot": 2, "key": "live", "extra": 1}),
    );
    assert_eq!(
        merge_shared_credential_fields(target, &rich),
        r#"{"claudeAiOauth": {}, "keychainOverflow": {"slot": 1, "key": "k"}}"#
    );
    assert_eq!(
        merge_shared_credential_fields(r#"{"claudeAiOauth": {}}"#, &rich),
        r#"{"claudeAiOauth": {}}"#
    );
}

// ---------------------------------------------------------------------------
// Backups: files, .enc-wins, .prev, strict delete
// ---------------------------------------------------------------------------

#[test]
fn layout_names_match_python() {
    let f = fx(Platform::Linux);
    let store = f.store();
    let root = f.root().join("backups");
    assert_eq!(
        store.backup_enc_path("1", "a@b.c"),
        root.join("credentials/.creds-1-a@b.c.enc")
    );
    assert_eq!(
        store.prev_backup_path("1", "a@b.c"),
        root.join("credentials/.creds-1-a@b.c.enc.prev")
    );
    assert_eq!(
        store.layout().config_backup_path("1", "a@b.c"),
        root.join("configs/.claude-config-1-a@b.c.json")
    );
    assert_eq!(store.layout().sequence_file, root.join("sequence.json"));
    assert_eq!(
        CredentialStore::backup_username("1", "a@b.c"),
        "account-1-a@b.c"
    );
    assert_eq!(
        CredentialStore::prev_backup_username("1", "a@b.c"),
        "account-1-a@b.c.prev"
    );
}

#[test]
fn file_backups_round_trip_with_a_prev_generation() {
    let f = fx(Platform::Linux);
    let store = f.store();
    store
        .write_account_credentials("1", "a@b.c", "gen-1")
        .unwrap();
    let enc = store.backup_enc_path("1", "a@b.c");
    assert_eq!(std::fs::read_to_string(&enc).unwrap(), b64_encode("gen-1"));
    assert_eq!(b64_encode("gen-1"), "Z2VuLTE=");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&enc).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let dir = &store.layout().credentials_dir;
        assert_eq!(
            std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    assert!(
        !store.prev_backup_path("1", "a@b.c").exists(),
        "nothing to retain yet"
    );

    store
        .write_account_credentials("1", "a@b.c", "gen-2")
        .unwrap();
    assert_eq!(store.read_account_credentials("1", "a@b.c", false), "gen-2");
    assert_eq!(store.read_previous_backup("1", "a@b.c"), "gen-1");

    // An identical rewrite keeps the real previous generation.
    store
        .write_account_credentials("1", "a@b.c", "gen-2")
        .unwrap();
    assert_eq!(store.read_previous_backup("1", "a@b.c"), "gen-1");

    store.delete_account_credentials("1", "a@b.c");
    assert!(!enc.exists());
    assert!(!store.prev_backup_path("1", "a@b.c").exists());
    assert_eq!(
        store.read_account_credentials_ex("1", "a@b.c", false),
        (String::new(), false)
    );
    assert!(f.kc.calls().is_empty(), "no Keychain off macOS");
}

#[cfg(unix)]
#[test]
fn an_unreadable_enc_is_unreadable_not_absent() {
    use std::os::unix::fs::PermissionsExt;
    let f = fx(Platform::Linux);
    let store = f.store();
    store
        .write_account_credentials("1", "a@b.c", "gen-1")
        .unwrap();
    let enc = store.backup_enc_path("1", "a@b.c");
    std::fs::set_permissions(&enc, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&enc).is_ok() {
        return; // running as root: permissions are not enforced
    }
    assert_eq!(
        store.read_account_credentials_ex("1", "a@b.c", false),
        (String::new(), true)
    );
}

#[test]
fn on_macos_the_enc_wins_over_the_keychain() {
    let f = mac();
    let store = f.store();
    f.kc.put_backup("account-1-a@b.c", "keychain-copy");
    let enc = store.backup_enc_path("1", "a@b.c");
    std::fs::create_dir_all(enc.parent().unwrap()).unwrap();
    std::fs::write(&enc, b64_encode("file-copy")).unwrap();
    assert_eq!(
        store.read_account_credentials("1", "a@b.c", false),
        "file-copy"
    );
    assert!(f.kc.calls().is_empty());

    // Corrupt or empty content falls through to the Keychain copy.
    for junk in ["!!!!", "", "Z2VuLTE"] {
        std::fs::write(&enc, junk).unwrap();
        assert_eq!(
            store.read_account_credentials_ex("1", "a@b.c", false),
            ("keychain-copy".into(), false),
            "{junk:?}"
        );
    }
}

#[test]
fn a_keychain_backup_write_reconciles_the_enc_away() {
    let f = mac();
    let store = f.store();
    let enc = store.backup_enc_path("1", "a@b.c");
    std::fs::create_dir_all(enc.parent().unwrap()).unwrap();
    std::fs::write(&enc, b64_encode("fallback")).unwrap();
    store
        .write_account_credentials("1", "a@b.c", "fresh")
        .unwrap();
    assert!(!enc.exists());
    assert_eq!(
        f.kc.backup_item("account-1-a@b.c").as_deref(),
        Some("fresh")
    );
    // The fallback generation was retained in the Keychain.
    assert_eq!(
        f.kc.backup_item("account-1-a@b.c.prev").as_deref(),
        Some("fallback")
    );
}

#[test]
fn an_unusable_keychain_backup_write_goes_to_the_enc_and_drops_the_item() {
    let f = mac();
    let store = f.store();
    f.kc.put_backup("account-1-a@b.c", "stale");
    f.kc.fail_set.store(true, Ordering::SeqCst);
    store
        .write_account_credentials("1", "a@b.c", "fresh")
        .unwrap();
    let enc = store.backup_enc_path("1", "a@b.c");
    assert_eq!(std::fs::read_to_string(&enc).unwrap(), b64_encode("fresh"));
    assert_eq!(f.kc.backup_item("account-1-a@b.c"), None);
    assert!(store.uses_file_backup_backend());
}

#[test]
fn strict_delete_fails_closed_when_the_keychain_cannot_delete() {
    let f = mac();
    let store = f.store();
    f.kc.put_backup("account-1-a@b.c", "material");
    f.kc.fail_delete.store(true, Ordering::SeqCst);
    let err = store
        .delete_account_credentials_strict("1", "a@b.c")
        .unwrap_err();
    assert!(matches!(err, Error::Credential(_)), "{err}");

    let f = fx(Platform::Linux);
    let store = f.store();
    store
        .write_account_credentials("1", "a@b.c", "material")
        .unwrap();
    store
        .delete_account_credentials_strict("1", "a@b.c")
        .unwrap();
    assert!(!store.backup_enc_path("1", "a@b.c").exists());
}

// ---------------------------------------------------------------------------
// Keychain backoff and the backup read cache
// ---------------------------------------------------------------------------

#[test]
fn backup_reads_do_not_probe_inside_the_cooldown() {
    let f = mac();
    let store = f.store();
    f.kc.fail_gets(|_| true);
    assert_eq!(
        store.read_account_credentials_ex("1", "a@b.c", false),
        (String::new(), true)
    );
    f.kc.heal_gets();
    f.kc.put_backup("account-2-b@b.c", "alive");
    f.kc.clear_calls();
    for _ in 0..5 {
        assert_eq!(
            store.read_account_credentials_ex("2", "b@b.c", false),
            (String::new(), true)
        );
    }
    assert!(
        f.kc.calls().is_empty(),
        "spawned security inside the cooldown"
    );
    f.clock.advance(KEYCHAIN_RECHECK_COOLDOWN);
    assert_eq!(
        store.read_account_credentials_ex("2", "b@b.c", false),
        ("alive".into(), false)
    );
}

#[test]
fn cached_backup_reads_are_served_from_the_cache_until_dropped() {
    let f = mac();
    let store = f.store();
    f.kc.put_backup("account-1-a@b.c", "v1");
    let gets = || f.kc.calls().iter().filter(|c| c.starts_with("get")).count();

    assert_eq!(store.read_account_credentials("1", "a@b.c", true), "v1");
    assert_eq!(store.read_account_credentials("1", "a@b.c", true), "v1");
    assert_eq!(gets(), 1, "the second display read hit the cache");

    // An uncached read always goes to the Keychain.
    f.kc.put_backup("account-1-a@b.c", "v2");
    assert_eq!(store.read_account_credentials("1", "a@b.c", false), "v2");
    assert_eq!(
        store.read_account_credentials("1", "a@b.c", true),
        "v1",
        "still cached"
    );

    // The TTL bounds it.
    f.clock.advance(BACKUP_READ_CACHE_TTL);
    assert_eq!(store.read_account_credentials("1", "a@b.c", true), "v2");

    // An own write drops it.
    store.write_account_credentials("1", "a@b.c", "v3").unwrap();
    f.kc.put_backup("account-1-a@b.c", "v4");
    assert_eq!(store.read_account_credentials("1", "a@b.c", true), "v4");

    // So does a registry change.
    f.kc.put_backup("account-1-a@b.c", "v5");
    let seq = &store.layout().sequence_file;
    std::fs::create_dir_all(seq.parent().unwrap()).unwrap();
    std::fs::write(seq, "{}").unwrap();
    assert_eq!(store.read_account_credentials("1", "a@b.c", true), "v5");
}

#[test]
fn a_failed_read_is_never_cached() {
    let f = mac();
    let store = f.store();
    f.kc.fail_gets(|_| true);
    assert_eq!(
        store.read_account_credentials_ex("1", "a@b.c", true),
        (String::new(), true)
    );
    f.kc.heal_gets();
    f.kc.put_backup("account-1-a@b.c", "alive");
    f.clock.advance(KEYCHAIN_RECHECK_COOLDOWN);
    assert_eq!(
        store.read_account_credentials_ex("1", "a@b.c", true),
        ("alive".into(), false)
    );
}

// ---------------------------------------------------------------------------
// The unclaimed stash
// ---------------------------------------------------------------------------

#[test]
fn a_stash_entry_round_trips_and_retires() {
    let f = fx(Platform::Linux);
    let store = f.store();
    let mut ctx = Map::new();
    ctx.insert("reason".into(), json!("foreign"));
    let id = store.write_unclaimed_credential(&oauth("u"), ctx).unwrap();

    // 20260101T000000-<12 hex>-<6 hex>: the fake clock starts 2026-01-01.
    let parts: Vec<&str> = id.split('-').collect();
    assert_eq!(parts[0], "20260101T000000");
    assert_eq!(parts[1].len(), 12);
    assert_eq!(parts[2].len(), 6);

    let dir = &store.layout().credentials_dir;
    let entry = dir.join(format!(".unclaimed-{id}.enc"));
    assert_eq!(
        std::fs::read_to_string(&entry).unwrap(),
        b64_encode(&oauth("u"))
    );
    let manifest = read_json(&dir.join(".unclaimed-manifest.json"));
    assert_eq!(manifest["schemaVersion"], 1);
    assert_eq!(
        manifest["entries"][&id],
        json!({"createdAt": "2026-01-01T00:00:00Z", "reason": "foreign"})
    );
    assert_eq!(store.read_stash_manifest_ex().1, ManifestVerdict::Ok);
    assert_eq!(store.read_unclaimed_credential(&id), (oauth("u"), false));
    assert!(store.list_unclaimed_credentials().contains_key(&id));
    assert!(store.stash_entry_files_exist());

    let second = store
        .write_unclaimed_credential(&oauth("u"), Map::new())
        .unwrap();
    assert_ne!(
        id, second,
        "identical bytes in one second still get distinct ids"
    );

    store.remove_unclaimed_credential(&id).unwrap();
    assert!(!entry.exists());
    assert!(!store.read_stash_manifest().contains_key(&id));
    assert!(store.read_stash_manifest().contains_key(&second));
    assert_eq!(store.read_unclaimed_credential(&id), (String::new(), false));
}

#[test]
fn orphan_entries_are_listed_without_metadata() {
    let f = fx(Platform::Linux);
    let store = f.store();
    assert!(
        !store.stash_entry_files_exist(),
        "no directory: nothing was stashed"
    );
    let dir = &store.layout().credentials_dir;
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(".unclaimed-orphan.enc"), b64_encode("x")).unwrap();
    std::fs::write(dir.join(".unclaimed-bad.enc"), "!!!").unwrap();
    let list = store.list_unclaimed_credentials();
    assert_eq!(list["orphan"], json!({"createdAt": null}));
    assert_eq!(
        store.read_unclaimed_credential("bad"),
        (String::new(), false)
    );
}

#[test]
fn a_corrupt_manifest_is_set_aside_on_the_next_write() {
    let f = fx(Platform::Linux);
    let store = f.store();
    let dir = store.layout().credentials_dir.clone();
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = dir.join(".unclaimed-manifest.json");
    for (bytes, what) in [
        (&b"{not json"[..], "unparseable"),
        (&b"{\"entries\": []}"[..], "entries not an object"),
        (&b"[1]"[..], "not an object"),
        (&[0xff, 0xfe][..], "undecodable"),
    ] {
        std::fs::write(&manifest, bytes).unwrap();
        assert_eq!(
            store.read_stash_manifest_ex().1,
            ManifestVerdict::Corrupt,
            "{what}"
        );
    }
    std::fs::write(&manifest, "{not json").unwrap();
    let id = store.write_unclaimed_credential("c", Map::new()).unwrap();
    let aside = dir.join(".unclaimed-manifest.json.corrupt-1767225600");
    assert_eq!(std::fs::read_to_string(aside).unwrap(), "{not json");
    assert!(store.read_stash_manifest().contains_key(&id));
}

#[test]
fn an_unreadable_manifest_is_never_rewritten() {
    let f = fx(Platform::Linux);
    let store = f.store();
    let manifest = store
        .layout()
        .credentials_dir
        .join(".unclaimed-manifest.json");
    std::fs::create_dir_all(&manifest).unwrap(); // a directory cannot be read
    assert_eq!(
        store.read_stash_manifest_ex().1,
        ManifestVerdict::Unreadable
    );
    let err = store
        .write_unclaimed_credential("c", Map::new())
        .unwrap_err();
    assert!(matches!(err, Error::CredentialRead(_)), "{err}");
    assert!(manifest.is_dir());
}
