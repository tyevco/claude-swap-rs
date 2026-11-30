//! Credential storage: where credentials live and how they are read and
//! written. Ports `credentials.py`.
//!
//! Two stores:
//!
//! - **The active credential**, the one Claude Code uses: the macOS Keychain
//!   item `Claude Code-credentials` (hashed per profile, see [`services`]) and
//!   the plaintext `.credentials.json`; a managed API key lives in the
//!   Keychain item `Claude Code` or `primaryApiKey` in the global config.
//!   See [`active`].
//! - **Per-account backups**: base64 `.enc` files under `credentials/`, or on
//!   macOS the Keychain service `claude-swap` while the Keychain is usable,
//!   with one retained `.prev` generation each, and the write-only unclaimed
//!   stash. See [`backup`] and [`stash`].
//!
//! [`CredentialStore`] also learns, per process, whether the Keychain is
//! usable: a failed Keychain op drops it to file mode so one CLI invocation
//! cannot split-brain between backends, and a long-running process re-probes
//! after [`KEYCHAIN_RECHECK_COOLDOWN`]. A write that falls back to a file
//! pins file mode instead (see [`CredentialStore::pin_file_mode`]).
//!
//! The store reads its configuration from an [`Env`] (platform, Keychain,
//! clock) and a [`BackupLayout`] (where cswap's own files are); it never calls
//! into the switcher.

pub mod active;
pub mod backup;
pub mod services;
pub mod stash;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value};

use crate::keychain::Keychain;
use crate::{Env, Platform, Result, macos_keychain, pyjson};

pub use active::ActiveCredentials;
pub use services::{keychain_service_name, keychain_services};
pub use stash::ManifestVerdict;

/// Keychain service of per-account backups (`security` CLI on macOS).
pub const SECURITY_SERVICE: &str = "claude-swap";

/// Keychain service of Claude Code's active OAuth credential.
pub const CLAUDE_CODE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// Keychain service of Claude Code's active managed API key (`/login` with an
/// `sk-ant-…` key). Claude Code resolves it on a separate auth axis
/// (`getApiKeyFromConfigOrMacOSKeychain`). Off macOS the managed key lives in
/// the global config as `primaryApiKey`.
pub const CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE: &str = "Claude Code";

/// Attempts of the active OAuth Keychain read. A locked or contended login
/// Keychain can fail one `security` call transiently (just after wake, or
/// against Claude Code's statusline polling the same item); a second attempt
/// a moment later usually succeeds. An I/O backoff, not a race workaround.
pub const ACTIVE_READ_ATTEMPTS: u32 = 2;
pub const ACTIVE_READ_RETRY_DELAY: Duration = Duration::from_millis(300);

/// After a Keychain failure a long-running process re-probes this long after
/// the last failure: far longer than any CLI command runs, so a command never
/// re-probes, and short enough that a transient `security` timeout self-heals
/// within a minute.
pub const KEYCHAIN_RECHECK_COOLDOWN: Duration = Duration::from_secs(60);

/// How long a display read of a backup Keychain item may be served from the
/// per-slot cache. A dashboard repainting every few seconds must not spawn
/// `security` for every slot on every pass (about 8 spawns/s at 11 accounts,
/// and a stream of killed unlock dialogs once the login keychain locks).
/// Below the usage store's 180 s fetch floor, so a slot's next fetch always
/// re-reads after a rotation in another process.
pub const BACKUP_READ_CACHE_TTL: Duration = Duration::from_secs(60);

/// Prefixes of Anthropic OAuth tokens: access/setup-token and refresh token.
/// Mirrors Claude Code's `isAnthropicOAuthToken`.
const OAUTH_TOKEN_PREFIXES: [&str; 2] = ["sk-ant-oat", "sk-ant-ort"];

/// Whether a stored active credential is a raw managed API key rather than
/// OAuth JSON.
///
/// A managed key is a bare `sk-ant-…` string; every OAuth or setup-token
/// credential is a JSON object. The Console issues several key families
/// (`sk-ant-api03-…`, `sk-ant-usr-…`, service-account keys) and Claude Code
/// never inspects a stored key's prefix, so neither does this: any bare
/// `sk-ant-` value is a key unless it carries an OAuth token prefix. That
/// exclusion keeps a raw `sk-ant-oat…` setup token from being activated as a key.
pub fn looks_like_api_key(credentials: Option<&str>) -> bool {
    let Some(text) = credentials.map(str::trim) else {
        return false;
    };
    if text.is_empty() || text.starts_with('{') {
        return false;
    }
    text.starts_with("sk-ant-") && !OAUTH_TOKEN_PREFIXES.iter().any(|p| text.starts_with(p))
}

/// Parse a JSON credential object, excluding managed API keys.
fn credential_object(credentials: Option<&str>) -> Option<Map<String, Value>> {
    let text = credentials.filter(|c| !c.is_empty())?;
    if looks_like_api_key(Some(text)) {
        return None;
    }
    match serde_json::from_str(text) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// Siblings of `claudeAiOauth` that hold machine-shared OAuth integrations,
/// rotating independently of any account slot: on activation the live copy
/// is authoritative. Everything else, known (`trustedDeviceToken` is enrolled
/// per account) or unknown, stays with the target slot: a stale restore of an
/// unlisted shared field merely re-prompts, while carrying a live
/// account-bound field across a switch would present one account's credential
/// under another. `keychainOverflow` (Claude Code 2.1.331+) points at a
/// machine-level Keychain item cswap never swaps; it follows the machine only
/// while it holds nothing but `slot` and `key`.
pub const SHARED_CREDENTIAL_KEYS: [&str; 6] = [
    "mcpOAuth",
    "mcpOAuthClientConfig",
    "mcpXaaIdp",
    "mcpXaaIdpConfig",
    "pluginSecrets",
    "keychainOverflow",
];

/// Account-scoped siblings cswap knows: the login itself, and the token
/// enrolled per (device, account) at `/login`.
pub const ACCOUNT_CREDENTIAL_KEYS: [&str; 2] = ["claudeAiOauth", "trustedDeviceToken"];

/// The machine-shared fields of a Claude OAuth credential object.
///
/// `None` when the input is not a JSON credential object (missing, malformed,
/// or a managed API key). A map, including an empty one, is authoritative for
/// every shared key: a key absent here is absent from the machine's state.
/// Keys keep the order they have in the credential.
pub fn shared_credential_fields(credentials: Option<&str>) -> Option<Map<String, Value>> {
    let data = credential_object(credentials)?;
    if data.contains_key("claudeAiOauth") {
        // An unknown sibling defaults to slot-owned, silently; leave a trace
        // so a new shared key in a newer Claude Code gets noticed.
        let mut unrecognized: Vec<&str> = data
            .keys()
            .map(String::as_str)
            .filter(|k| !SHARED_CREDENTIAL_KEYS.contains(k) && !ACCOUNT_CREDENTIAL_KEYS.contains(k))
            .collect();
        if !unrecognized.is_empty() {
            unrecognized.sort_unstable();
            log::debug!(
                "Live credential has sibling keys cswap does not recognize (a newer \
                 Claude Code?), treating them as slot-owned: {unrecognized:?}"
            );
        }
    }
    Some(
        data.into_iter()
            .filter(|(k, _)| SHARED_CREDENTIAL_KEYS.contains(&k.as_str()))
            .collect(),
    )
}

/// Compose a target Claude login with the machine's shared fields.
///
/// The shared keys are wholly live-owned, presence and absence alike: the
/// target's copies are discarded and `shared_fields` supplies the current
/// generation. The exception is a `keychainOverflow` pointer on either side
/// that carries more than `slot` and `key` (or is not an object): the target's
/// own pointer, or none, is kept as stored. Returns `target_credentials`
/// unchanged when it is not a JSON credential object carrying a Claude login
/// (managed keys and opaque legacy shapes stay activatable verbatim).
pub fn merge_shared_credential_fields(
    target_credentials: &str,
    shared_fields: &Map<String, Value>,
) -> String {
    let Some(target) = credential_object(Some(target_credentials)) else {
        return target_credentials.to_owned();
    };
    if !target.contains_key("claudeAiOauth") {
        return target_credentials.to_owned();
    }
    let mut composed: Map<String, Value> = target
        .iter()
        .filter(|(k, _)| !SHARED_CREDENTIAL_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, v) in shared_fields {
        composed.insert(k.clone(), v.clone());
    }
    let empty = Value::Object(Map::new());
    let pointers = [
        shared_fields.get("keychainOverflow").unwrap_or(&empty),
        target.get("keychainOverflow").unwrap_or(&empty),
    ];
    let rich = |p: &Value| match p {
        Value::Object(m) => !m.keys().all(|k| k == "slot" || k == "key"),
        _ => true,
    };
    if pointers.iter().any(|p| rich(p)) {
        composed.shift_remove("keychainOverflow");
        if let Some(own) = target.get("keychainOverflow") {
            composed.insert("keychainOverflow".into(), own.clone());
        }
    }
    pyjson::dumps(&Value::Object(composed))
}

/// The value Claude Code stores in `customApiKeyResponses.approved`: the last
/// 20 characters, as its `normalizeApiKeyForConfig` (`apiKey.slice(-20)`).
/// Anything else makes Claude Code re-prompt to approve the key.
pub fn approved_form(api_key: &str) -> String {
    let key = api_key.trim();
    let n = key.chars().count();
    key.chars().skip(n.saturating_sub(20)).collect()
}

/// Where cswap keeps its own files, the part the store needs.
#[derive(Debug, Clone)]
pub struct BackupLayout {
    /// Backup `.enc`/`.prev` files and the unclaimed stash.
    pub credentials_dir: PathBuf,
    /// Per-account config snapshots.
    pub configs_dir: PathBuf,
    /// The account registry. Its stat is the "did the account set change?"
    /// signal the backup read cache is keyed on.
    pub sequence_file: PathBuf,
}

impl BackupLayout {
    /// The layout under a backup root (see [`crate::paths::backup_root`]).
    pub fn under(root: &Path) -> Self {
        BackupLayout {
            credentials_dir: root.join("credentials"),
            configs_dir: root.join("configs"),
            sequence_file: root.join("sequence.json"),
        }
    }

    /// `configs/.claude-config-<num>-<email>.json`: a slot's config snapshot.
    pub fn config_backup_path(&self, account_num: &str, email: &str) -> PathBuf {
        self.configs_dir
            .join(format!(".claude-config-{account_num}-{email}.json"))
    }
}

/// Where the most recent active-credential write landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveBackend {
    Keychain,
    File,
}

impl ActiveBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            ActiveBackend::Keychain => "keychain",
            ActiveBackend::File => "file",
        }
    }
}

/// The store's per-process knowledge of the Keychain. One lock guards it all
/// (the menu bar's display worker and engine share a store); it is never held
/// across a Keychain call.
#[derive(Debug, Default)]
struct KeychainState {
    /// Where ops are routed. `None`: not yet probed. Sticky `Some(false)`
    /// after a failure (until the cooldown) or a pin (for good).
    usable: Option<bool>,
    /// When file mode came from a real failure, when to re-probe. `None` for
    /// no pending re-probe (never failed, or pinned).
    disabled_until: Option<SystemTime>,
    /// File mode was chosen by a fallback write, not forced by a failed read.
    file_mode_is_ours: bool,
    /// Whether the latest Keychain op failed. An observation, separate from
    /// `usable`, which a pin overwrites as a routing choice.
    op_failed: bool,
    /// Whether the active OAuth read itself could not reach the Keychain.
    /// Per item: a backup read succeeding says nothing about this one.
    active_read_failed: bool,
    /// What the pin observed about the residual active item. `None`: never
    /// pinned. `Some(true)`: its delete returned, nothing can shadow the file.
    residual_verdict: Option<bool>,
    /// The current pin came from the OAuth write fallback, so it points at
    /// `.credentials.json` (see `lift_pin_if_oauth_file_gone`).
    pinned_to_oauth_file: bool,
    last_active_backend: Option<ActiveBackend>,
    /// The cooldown deadline already announced in the log.
    backoff_announced_until: Option<SystemTime>,
}

/// `sequence.json`'s (inode, mtime ns, size).
type Generation = (u64, i128, u64);

#[derive(Debug, Default)]
struct BackupReadCache {
    entries: HashMap<(String, String), (String, SystemTime)>,
    /// Bumped on every drop; a fill that raced a drop is not stored.
    epoch: u64,
    generation: Option<Generation>,
}

/// Owns the active and per-account backup credential stores.
///
/// One store per switcher: the Keychain capability state is per process,
/// learned from real `security` calls.
pub struct CredentialStore {
    env: Env,
    layout: BackupLayout,
    state: Mutex<KeychainState>,
    cache: Mutex<BackupReadCache>,
    account_name: OnceLock<String>,
}

impl std::fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialStore")
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

impl CredentialStore {
    pub fn new(env: Env, layout: BackupLayout) -> Self {
        CredentialStore {
            env,
            layout,
            state: Mutex::new(KeychainState::default()),
            cache: Mutex::new(BackupReadCache::default()),
            account_name: OnceLock::new(),
        }
    }

    pub fn env(&self) -> &Env {
        &self.env
    }

    pub fn layout(&self) -> &BackupLayout {
        &self.layout
    }

    fn state(&self) -> MutexGuard<'_, KeychainState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_macos(&self) -> bool {
        self.env.platform == Platform::MacOs
    }

    fn now(&self) -> SystemTime {
        self.env.clock.now()
    }

    /// The active-credential item's account name (Claude Code's `getUsername()`).
    fn account(&self) -> &str {
        self.account_name
            .get_or_init(|| macos_keychain::keychain_account_name(&self.env))
    }

    /// Where the most recent active-credential write landed, for the
    /// post-switch follow-up message.
    pub fn last_active_backend(&self) -> Option<ActiveBackend> {
        self.state().last_active_backend
    }

    /// Run a Keychain op, learning Keychain usability.
    ///
    /// A success (including "not found") marks the Keychain usable, but only
    /// flips routing `None -> true`, never `false -> true`: once an op failed
    /// this run the store stays in file mode. A failure marks it unusable,
    /// arms the re-probe cooldown and is returned for the caller to fall back.
    ///
    /// The success also clears `op_failed` unconditionally: routing is a
    /// deliberately sticky choice, but whether the Keychain answers is a fact,
    /// and a call that just returned is proof it does. Recording only failures
    /// made one transient timeout permanent once a later write pinned (the pin
    /// zeroes the cooldown that would otherwise mask it).
    fn kc_call<T>(&self, op: impl FnOnce(&dyn Keychain) -> Result<T>) -> Result<T> {
        let result = op(&*self.env.keychain);
        let mut s = self.state();
        match &result {
            Err(_) => {
                s.op_failed = true;
                s.usable = Some(false);
                s.disabled_until = Some(self.now() + KEYCHAIN_RECHECK_COOLDOWN);
            }
            Ok(_) => {
                s.op_failed = false;
                if s.usable.is_none() {
                    s.usable = Some(true);
                }
            }
        }
        result
    }

    /// Whether credential ops should target the macOS Keychain right now.
    ///
    /// False off macOS. On macOS, true until a Keychain op fails. A failure's
    /// cooldown lets a long-running process re-probe once it lapses; a pinned
    /// file mode has no deadline and stays.
    pub fn use_keychain(&self) -> bool {
        if !self.is_macos() {
            return false;
        }
        let mut s = self.state();
        Self::expire_cooldown(&mut s, self.now());
        s.usable != Some(false)
    }

    fn expire_cooldown(s: &mut KeychainState, now: SystemTime) {
        if s.usable == Some(false)
            && let Some(until) = s.disabled_until
            && now >= until
        {
            s.usable = None;
            s.disabled_until = None;
        }
    }

    /// Pin file mode for the rest of the process: no Keychain re-probe.
    ///
    /// A read timeout is safe to recover from, but an active-credential write
    /// that fell back to the file is not: its best-effort delete of the old
    /// Keychain item may have failed, and re-probing later could read that
    /// residual and show the wrong account. Clears any pending re-probe.
    ///
    /// `residual_cleared` is the caller's observation of that delete. True:
    /// nothing can shadow the file, so the failure flags are settled (the past,
    /// not the future). False: a residual may survive, however many unrelated
    /// items answer afterwards.
    pub fn pin_file_mode(&self, residual_cleared: bool) {
        Self::pin_locked(&mut self.state(), residual_cleared);
    }

    fn pin_locked(s: &mut KeychainState, residual_cleared: bool) {
        s.usable = Some(false);
        s.disabled_until = None;
        s.file_mode_is_ours = true;
        s.residual_verdict = Some(residual_cleared);
        // Only the OAuth write fallback marks a pin liftable, right after this.
        s.pinned_to_oauth_file = false;
        if residual_cleared {
            s.op_failed = false;
            s.active_read_failed = false;
        }
    }

    /// The Keychain cannot be asked, so an empty read proves nothing.
    ///
    /// True only when a Keychain op failed and none has succeeded since, and
    /// routing is off the Keychain. Asks through the cooldown check, so a
    /// lapsed cooldown clears it; false off macOS.
    pub fn keychain_unreadable(&self) -> bool {
        if self.use_keychain() || !self.is_macos() {
            return false;
        }
        self.state().op_failed
    }

    /// Whether per-account backup writes go to `.enc` files rather than the
    /// Keychain. Linux, WSL, Windows and unknown platforms always use files
    /// (Windows' Credential Manager rejects entries over about 2,500 bytes);
    /// macOS uses the Keychain while it is usable.
    pub fn uses_file_backup_backend(&self) -> bool {
        !self.use_keychain()
    }
}

/// Create `dir` and its parents, new directories owner-only (0700).
fn ensure_private_dir(env: &Env, dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    env.check_write(dir)?;
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)?;
    Ok(())
}
