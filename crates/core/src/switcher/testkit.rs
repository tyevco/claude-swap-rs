//! Test harness for the switcher, shared by every slice's tests. Ports the
//! Python fixtures of `tests/conftest.py` and the per-file helpers the
//! switcher tests keep re-declaring:
//!
//! | Python | Here |
//! |---|---|
//! | `temp_home` (+ the autouse home/keychain/network guards) | [`Harness::new`] / [`Harness::on`]: a sandboxed [`Env`] with a [`FakeKeychain`] |
//! | `ClaudeAccountSwitcher()` | [`Harness::sw`] (built once), [`Harness::switcher`] (another one on the same home) |
//! | `capsys.readouterr().out` / `.err` | [`Harness::stdout`] / [`Harness::stderr`] |
//! | `mock_claude_config` | [`Harness::mock_claude_config`] |
//! | `mock_org_claude_config` / `mock_personal_claude_config` | [`Harness::mock_org_claude_config`] / [`Harness::mock_personal_claude_config`] |
//! | `mock_credentials_file` | [`Harness::mock_credentials_file`] |
//! | `sample_sequence_data` (+ `_with_org`, `_pre_v06`) | [`sample_sequence_data`], [`sample_sequence_data_with_org`], [`sample_sequence_data_pre_v06`] |
//! | `_write(switcher, data)` | [`Harness::write_sequence`] |
//! | `PolicyStoreBase._setup/_seed/_fleet/_record`, `_make_live` | [`Harness::init`], [`Harness::seed`], [`Harness::fleet`], [`Harness::record`], [`Harness::make_live`] |
//! | `_oauth_creds(token, expires_in_s)` | [`Harness::oauth_creds`] |
//! | `monkeypatch.setattr(ClaudeAccountSwitcher, "_write_json", …)` etc. | [`Harness::inject`] with a [`Fault`] matcher |
//! | `block_real_keychain` + a `KeychainError` patch | [`FakeKeychain::lock`] |
//! | `patch("claude_swap.oauth.try_refresh_oauth_credentials", …)` | [`Harness::on_refresh`] / [`Harness::refresh_returns`] (another switcher: `sw.hooks.set_refresh`) |
//! | `patch("claude_swap.oauth.fetch_oauth_profile", …)` | [`Harness::on_profile`] |
//! | `patch.object(s, "_read_active_credentials", …)` | [`Harness::active_reads`] |
//! | `patch("claude_swap.oauth.try_fetch_usage_for_account", …)` | [`Harness::on_usage`] / [`Harness::usage_returns`] |
//! | `patch("claude_swap.signin.run", …)` | [`Harness::on_signin`] |
//! | `monkeypatch.setattr("builtins.input", …)` | [`Harness::input`] |
//! | a patched `FileLock` (held, failing) | [`Fault::ConsumeLock`] (an error reads as held), [`Fault::AccountLock`] |

// Later slices' tests use the parts this slice's do not.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use tempfile::TempDir;

use super::console::{Captured, Console, ScriptedInput};
use super::{Fault, Switcher, UsageCall};
use crate::credentials::ActiveCredentials;
use crate::keychain::{Keychain, MemoryKeychain};
use crate::oauth::{Identity, RefreshOutcome, UsageOutcome};
use crate::paths::backup_root;
use crate::printer::Printer;
use crate::signin::{SignIn, SignInOptions};
use crate::{Env, Error, Platform, Result, oauth, pyjson};

type FaultFn = Box<dyn FnMut(Fault<'_>) -> Result<()> + Send>;

/// The switcher's fault injection point (see [`Fault`]).
#[derive(Default)]
pub(crate) struct FaultHook(Mutex<Option<FaultFn>>);

impl FaultHook {
    /// Run `f` at every fault point until [`FaultHook::clear`]; an `Err` it
    /// returns is what the faulted operation returns.
    pub(crate) fn set(&self, f: impl FnMut(Fault<'_>) -> Result<()> + Send + 'static) {
        *self.0.lock().unwrap() = Some(Box::new(f));
    }

    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }

    pub(crate) fn fire(&self, at: Fault<'_>) -> Result<()> {
        match self.0.lock().unwrap().as_mut() {
            Some(f) => f(at),
            None => Ok(()),
        }
    }
}

pub(crate) type RefreshFn = Arc<dyn Fn(&str) -> RefreshOutcome + Send + Sync>;
pub(crate) type ProfileFn = Arc<dyn Fn(&str) -> Option<Identity> + Send + Sync>;
pub(crate) type UsageFn = Arc<dyn Fn(&Switcher, &UsageCall<'_>) -> UsageOutcome + Send + Sync>;
pub(crate) type SignInFn = Arc<dyn Fn(&SignInOptions) -> Result<Option<SignIn>> + Send + Sync>;

/// Stand-ins for the network and the live store (Python's suite patches
/// `oauth.try_refresh_oauth_credentials`, `oauth.fetch_oauth_profile` and
/// `_read_active_credentials`). The hook is cloned out before it runs, so it
/// may call back into a switcher.
#[derive(Default)]
pub(crate) struct Hooks {
    refresh: Mutex<Option<RefreshFn>>,
    profile: Mutex<Option<ProfileFn>>,
    active: Mutex<Option<ActiveCredentials>>,
    usage: Mutex<Option<UsageFn>>,
    signin: Mutex<Option<SignInFn>>,
}

impl Hooks {
    pub(crate) fn refresh(&self) -> Option<RefreshFn> {
        self.refresh.lock().unwrap().clone()
    }

    pub(crate) fn profile(&self) -> Option<ProfileFn> {
        self.profile.lock().unwrap().clone()
    }

    pub(crate) fn active(&self) -> Option<ActiveCredentials> {
        self.active.lock().unwrap().clone()
    }

    pub(crate) fn usage(&self) -> Option<UsageFn> {
        self.usage.lock().unwrap().clone()
    }

    pub(crate) fn signin(&self) -> Option<SignInFn> {
        self.signin.lock().unwrap().clone()
    }

    pub(crate) fn set_usage(&self, f: UsageFn) {
        *self.usage.lock().unwrap() = Some(f);
    }

    pub(crate) fn set_signin(&self, f: SignInFn) {
        *self.signin.lock().unwrap() = Some(f);
    }

    pub(crate) fn set_refresh(&self, f: RefreshFn) {
        *self.refresh.lock().unwrap() = Some(f);
    }

    pub(crate) fn set_profile(&self, f: ProfileFn) {
        *self.profile.lock().unwrap() = Some(f);
    }

    pub(crate) fn set_active(&self, active: Option<ActiveCredentials>) {
        *self.active.lock().unwrap() = active;
    }
}

/// An injected I/O failure (Python's `OSError("… (injected)")`).
pub(crate) fn injected(what: &str) -> Error {
    Error::Io(std::io::Error::other(format!("{what} (injected)")))
}

/// The in-memory Keychain of the Python suite's `block_real_keychain`, which
/// can also be locked: every call then fails like a locked login Keychain.
#[derive(Debug, Default)]
pub(crate) struct FakeKeychain {
    pub(crate) inner: MemoryKeychain,
    locked: AtomicBool,
}

impl FakeKeychain {
    pub(crate) fn lock(&self, locked: bool) {
        self.locked.store(locked, Ordering::SeqCst);
    }

    fn check(&self) -> Result<()> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(Error::Keychain("keychain locked (injected)".into()));
        }
        Ok(())
    }
}

impl Keychain for FakeKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        self.check()?;
        self.inner.get(service, account)
    }
    fn exists(&self, service: &str, account: &str) -> bool {
        self.inner.exists(service, account)
    }
    fn set(&self, service: &str, account: &str, value: &str) -> Result<()> {
        self.check()?;
        self.inner.set(service, account, value)
    }
    fn delete(&self, service: &str, account: &str) -> Result<()> {
        self.check()?;
        self.inner.delete(service, account)
    }
}

/// `sample_sequence_data`.
pub(crate) fn sample_sequence_data() -> Value {
    json!({
        "activeAccountNumber": 1,
        "lastUpdated": "2024-01-01T00:00:00Z",
        "sequence": [1, 2],
        "accounts": {
            "1": {"email": "account1@example.com", "uuid": "uuid-1", "added": "2024-01-01T00:00:00Z"},
            "2": {"email": "account2@example.com", "uuid": "uuid-2", "added": "2024-01-02T00:00:00Z"},
        },
    })
}

/// `sample_sequence_data_with_org`: one email, an org slot and a personal one.
pub(crate) fn sample_sequence_data_with_org() -> Value {
    json!({
        "activeAccountNumber": 1,
        "lastUpdated": "2024-01-01T00:00:00Z",
        "sequence": [1, 2],
        "accounts": {
            "1": {
                "email": "user@example.com", "uuid": "user-uuid",
                "organizationUuid": "org-uuid-5678", "organizationName": "Acme Corp",
                "added": "2024-01-01T00:00:00Z",
            },
            "2": {
                "email": "user@example.com", "uuid": "user-uuid",
                "organizationUuid": "", "organizationName": "",
                "added": "2024-01-02T00:00:00Z",
            },
        },
    })
}

/// `sample_sequence_data_pre_v06`: records without org fields.
pub(crate) fn sample_sequence_data_pre_v06() -> Value {
    json!({
        "activeAccountNumber": 1,
        "lastUpdated": "2024-01-01T00:00:00Z",
        "sequence": [1, 2],
        "accounts": {
            "1": {"email": "user@example.com", "uuid": "user-uuid-1234", "added": "2024-01-01T00:00:00Z"},
            "2": {"email": "other@example.com", "uuid": "other-uuid-5678", "added": "2024-01-02T00:00:00Z"},
        },
    })
}

/// A sandboxed home with one switcher on it.
pub(crate) struct Harness {
    pub(crate) tmp: TempDir,
    pub(crate) env: Env,
    pub(crate) home: PathBuf,
    pub(crate) keychain: Arc<FakeKeychain>,
    pub(crate) sw: Switcher,
    console: Console,
    out: Captured,
    err: Captured,
}

impl Harness {
    /// `temp_home` on Linux, with `~/.claude` created.
    pub(crate) fn new() -> Self {
        Self::on(Platform::Linux)
    }

    /// `temp_home` on `platform`.
    pub(crate) fn on(platform: Platform) -> Self {
        Self::with_env(platform, |env| env)
    }

    /// `temp_home` on `platform`, with `edit` applied to the environment
    /// (variables, clock) before the switcher is built.
    pub(crate) fn with_env(platform: Platform, edit: impl FnOnce(Env) -> Env) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let keychain = Arc::new(FakeKeychain::default());
        let env = edit(Env::sandbox(tmp.path(), platform).with_keychain(keychain.clone()));
        let home = env.home.clone();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let (console, out, err) = Console::captured(Printer::default());
        let mut sw = Switcher::at(env.clone(), console.clone(), false, backup_root(&env));
        sw.fetch_stagger = std::time::Duration::ZERO;
        Harness {
            tmp,
            env,
            home,
            keychain,
            sw,
            console,
            out,
            err,
        }
    }

    /// Another switcher on the same home and console (Python constructing a
    /// second `ClaudeAccountSwitcher()`).
    pub(crate) fn switcher(&self) -> Switcher {
        let mut sw = Switcher::at(
            self.env.clone(),
            self.console.clone(),
            false,
            backup_root(&self.env),
        );
        sw.fetch_stagger = std::time::Duration::ZERO;
        sw
    }

    /// The lines the next prompts read (`monkeypatch.setattr("builtins.input", …)`).
    pub(crate) fn input(&self) -> ScriptedInput {
        self.console.scripted_input()
    }

    /// Answer every usage request with `f` (Python patches
    /// `oauth.try_fetch_usage_for_account`). It gets the switcher, so an
    /// idle account's refresh can go through `sw.consume_backup_grant`.
    pub(crate) fn on_usage(
        &self,
        f: impl Fn(&Switcher, &UsageCall<'_>) -> UsageOutcome + Send + Sync + 'static,
    ) {
        self.sw.hooks.set_usage(Arc::new(f));
    }

    /// Answer every usage request with `outcome`; returns the requests made,
    /// as `(account_num, credentials, is_active)`, in order.
    pub(crate) fn usage_returns(
        &self,
        outcome: UsageOutcome,
    ) -> Arc<Mutex<Vec<(String, String, bool)>>> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        self.on_usage(move |_, call| {
            seen.lock().unwrap().push((
                call.account_num.to_owned(),
                call.credentials.to_owned(),
                call.is_active,
            ));
            outcome.clone()
        });
        calls
    }

    /// Answer every sign-in with `f` (Python patches `signin.run`).
    pub(crate) fn on_signin(
        &self,
        f: impl Fn(&SignInOptions) -> Result<Option<SignIn>> + Send + Sync + 'static,
    ) {
        self.sw.hooks.set_signin(Arc::new(f));
    }

    /// What was printed to stdout since the last call.
    pub(crate) fn stdout(&self) -> String {
        self.out.take()
    }

    /// What was printed to stderr since the last call.
    pub(crate) fn stderr(&self) -> String {
        self.err.take()
    }

    /// Fail the operations `f` picks (see [`FaultHook::set`]).
    pub(crate) fn inject(&self, f: impl FnMut(Fault<'_>) -> Result<()> + Send + 'static) {
        self.sw.faults.set(f);
    }

    /// Stop injecting.
    pub(crate) fn heal(&self) {
        self.sw.faults.clear();
    }

    /// Answer every refresh POST with `f` (it gets the POSTed credential).
    pub(crate) fn on_refresh(&self, f: impl Fn(&str) -> RefreshOutcome + Send + Sync + 'static) {
        self.sw.hooks.set_refresh(Arc::new(f));
    }

    /// Answer every refresh POST with `outcome`; returns the POSTed
    /// credentials, in order.
    pub(crate) fn refresh_returns(&self, outcome: RefreshOutcome) -> Arc<Mutex<Vec<String>>> {
        let posted = Arc::new(Mutex::new(Vec::new()));
        let seen = posted.clone();
        self.on_refresh(move |creds| {
            seen.lock().unwrap().push(creds.to_owned());
            outcome.clone()
        });
        posted
    }

    /// Answer every profile lookup with `f` (it gets the access token).
    pub(crate) fn on_profile(&self, f: impl Fn(&str) -> Option<Identity> + Send + Sync + 'static) {
        self.sw.hooks.set_profile(Arc::new(f));
    }

    /// Make every live-store read return `active`.
    pub(crate) fn active_reads(&self, active: ActiveCredentials) {
        self.sw.hooks.set_active(Some(active));
    }

    /// `_setup_directories()` + `_write_json(sequence_file, data)`.
    pub(crate) fn write_sequence(&self, data: &Value) {
        self.sw.setup_directories().unwrap();
        self.sw
            .write_json(&self.sw.sequence_file, data.as_object().unwrap())
            .unwrap();
    }

    /// `PolicyStoreBase._setup`: directories and an empty `sequence.json`.
    pub(crate) fn init(&self) {
        self.sw.setup_directories().unwrap();
        self.sw.init_sequence_file().unwrap();
    }

    /// The roster as stored.
    pub(crate) fn seq(&self) -> Map<String, Value> {
        self.sw.get_sequence_data().unwrap().unwrap()
    }

    /// One slot's record as stored.
    pub(crate) fn record(&self, num: &str) -> Map<String, Value> {
        self.seq()["accounts"][num].as_object().unwrap().clone()
    }

    /// `sequence.json`'s bytes.
    pub(crate) fn sequence_bytes(&self) -> Vec<u8> {
        std::fs::read(&self.sw.sequence_file).unwrap()
    }

    /// Write a roster as a hand edit would (`json.dumps(data, indent=2)`),
    /// bypassing the switcher.
    pub(crate) fn hand_edit(&self, text: &str) {
        std::fs::write(&self.sw.sequence_file, text).unwrap();
    }

    /// `PolicyStoreBase._seed`: a fully switchable slot (credential and
    /// config backups present), its record added, `sequence` kept sorted,
    /// the first seeded slot made active, `lastUpdated` backdated so a
    /// restamp is observable.
    pub(crate) fn seed(&self, num: i64, email: &str) {
        let n = num.to_string();
        self.sw
            .write_account_credentials(
                &n,
                email,
                &pyjson::dumps(&json!({"claudeAiOauth": {
                    "accessToken": format!("sk-{num}"), "refreshToken": format!("rt-{num}")}})),
            )
            .unwrap();
        self.sw
            .write_account_config(
                &n,
                email,
                &pyjson::dumps(&json!({"oauthAccount": {
                    "emailAddress": email, "accountUuid": format!("uuid-{num}")}})),
            )
            .unwrap();
        let mut data = self.sw.get_sequence_data().unwrap().unwrap_or_else(|| {
            json!({"activeAccountNumber": null, "lastUpdated": "", "sequence": [], "accounts": {}})
                .as_object()
                .unwrap()
                .clone()
        });
        data["accounts"].as_object_mut().unwrap().insert(
            n.clone(),
            json!({
                "email": email, "uuid": format!("uuid-{num}"),
                "organizationUuid": "", "organizationName": "",
                "added": "2024-01-01T00:00:00Z",
            }),
        );
        let seq = data["sequence"].as_array_mut().unwrap();
        if !seq.iter().any(|v| v.as_i64() == Some(num)) {
            seq.push(json!(num));
            seq.sort_by_key(|v| v.as_i64().unwrap_or(i64::MAX));
        }
        if data["activeAccountNumber"].is_null() {
            data.insert("activeAccountNumber".into(), json!(num));
        }
        data.insert("lastUpdated".into(), json!("2024-01-01T00:00:00Z"));
        self.sw.write_json(&self.sw.sequence_file, &data).unwrap();
    }

    /// `PolicyStoreBase._fleet`: `count` seeded slots,
    /// `account-<n>@example.test`.
    pub(crate) fn fleet(&self, count: i64) {
        self.init();
        for n in 1..=count {
            self.seed(n, &format!("account-{n}@example.test"));
        }
    }

    /// Point the live login at a seeded account.
    pub(crate) fn make_live(&self, email: &str, num: i64) {
        std::fs::write(
            self.home.join(".claude").join(".credentials.json"),
            pyjson::dumps(&json!({"claudeAiOauth": {
                "accessToken": format!("sk-live-{num}"), "refreshToken": format!("rt-live-{num}")}})),
        )
        .unwrap();
        std::fs::write(
            self.home.join(".claude.json"),
            pyjson::dumps(
                &json!({"oauthAccount": {"emailAddress": email, "accountUuid": format!("uuid-{num}")}}),
            ),
        )
        .unwrap();
    }

    /// `mock_claude_config`: `test@example.com`, no org.
    pub(crate) fn mock_claude_config(&self) -> PathBuf {
        self.write_claude_config(&json!({"oauthAccount": {
            "emailAddress": "test@example.com", "accountUuid": "test-uuid-1234"}}))
    }

    /// `mock_org_claude_config`: `user@example.com` in Acme Corp.
    pub(crate) fn mock_org_claude_config(&self) -> PathBuf {
        self.write_claude_config(&json!({"oauthAccount": {
            "emailAddress": "user@example.com", "accountUuid": "user-uuid-1234",
            "organizationUuid": "org-uuid-5678", "organizationName": "Acme Corp",
            "organizationRole": "primary_owner", "displayName": "Test User"}}))
    }

    /// `mock_personal_claude_config`: `user@example.com`, no org.
    pub(crate) fn mock_personal_claude_config(&self) -> PathBuf {
        self.write_claude_config(&json!({"oauthAccount": {
            "emailAddress": "user@example.com", "accountUuid": "user-uuid-1234"}}))
    }

    fn write_claude_config(&self, config: &Value) -> PathBuf {
        let path = self.home.join(".claude.json");
        std::fs::write(&path, pyjson::dumps(config)).unwrap();
        path
    }

    /// `mock_credentials_file`: the Linux/WSL plaintext active credential.
    pub(crate) fn mock_credentials_file(&self) -> PathBuf {
        let path = self.home.join(".claude").join(".credentials.json");
        std::fs::write(
            &path,
            pyjson::dumps(&json!({"accessToken": "test-token", "refreshToken": "test-refresh"})),
        )
        .unwrap();
        path
    }

    /// `_oauth_creds`: credential JSON whose access token expires
    /// `expires_in_s` from the harness clock's now.
    pub(crate) fn oauth_creds(&self, token: &str, expires_in_s: f64) -> String {
        let now = oauth::epoch_secs(self.env.clock.now());
        pyjson::dumps(&json!({"claudeAiOauth": {
            "accessToken": token,
            "refreshToken": format!("rt-{token}"),
            "expiresAt": ((now + expires_in_s) * 1000.0) as i64,
        }}))
    }
}
