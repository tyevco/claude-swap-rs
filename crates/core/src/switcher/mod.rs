//! The account switcher: the account roster (`sequence.json`), per-slot
//! backups, slot renumbering, per-account policy, and the glue between the
//! credential store, the usage store and session profiles. Ports
//! `switcher.py` (`ClaudeAccountSwitcher`).
//!
//! The Python class is about 9,100 lines; it is ported in slices. Method
//! groups live in submodules, each an `impl Switcher` block:
//!
//! | Submodule | Python method group |
//! |---|---|
//! | [`format`] | module-level helpers: `_pace_marker`, `_usage_rows`, `_format_usage_lines`, `_login_row`, `ERROR_NOTES`, `SENTINEL_NOTES`, `sentinel_note`, `last_seen_note`, `_plan_marker`, `_usage_entry_lines`, `_label_token_status`, `_fingerprint_head`, `_same_directory` |
//! | [`console`] | where `print()` and `printer.warning()` go (stdout/stderr, or a buffer in tests) |
//! | [`files`] | `__init__` setup: `_setup_directories`, `_read_json`, `_write_json`, `_salvage_unreadable`, `_is_running_in_container`, `_validate_email`, `_get_claude_config_path` |
//! | [`roster`] | `sequence.json` reads and identity lookups: `_init_sequence_file`, `_get_sequence_data(_migrated)`, `_migrate_org_fields`, `_get_next_account_number`, `_get_current_account`, `_get_current_identity_triple`, `_find_account_slot`, `_account_exists`, `_account_kind`, `_find_account_by_alias`, `_alias_in_use`, `_resolve_account_identifier`, `_get_display_tag`, `_tag_suffix`, `_refuse_session_shell`, `slot_for_directory`, `list_mappings`, `resolve_account`, `set_alias`, `unset_alias`, `list_aliases`, `account_email`, `current_account_number`, `has_live_login`, `account_identity`, `backfill_account_uuid` |
//! | [`credentials_io`] | the keychain-capability glue and backup wrappers: `_use_keychain`, `_read_credentials`, `_read_active_credentials`, `_refuse_degraded_capture`, `_read_capture_credentials`, `_write_credentials`, `_prepare_credentials_for_activation`, `_uses_file_backup_backend`, `_backup_enc_path`, `_post_backup_write`, `_read/_write/_delete_account_credentials(_strict/_ex)`, `_delete_account_files`, `_prune_mappings`, `_read/_write_account_config`, `_account_is_switchable`, the public `read/write_account_credentials`, `read_account_config`, `persist_backup_credentials` |
//! | [`sessions`] | session-profile lifecycle: `_session_dir`, `_live_session_pids`, `_ensure_no_live_session`, `_invalidate_session_credentials`, `_session_profile_ahead`, `_adopt_session_credential(_locked)`, `_adopt_before_relocation`, `_delete_session_profile`, `live_session_pids_for`, `_token_status_lines` |
//! | [`grant`] | the consume gate: `consume_backup_grant`, `_consume_backup_grant_locked`, `_live_login_holds`, `_retire_stash_entry`, `_adopt_stashed_successor`, `_DEMOTING_STASH_REASONS` |
//! | [`unclaimed`] | `list_unclaimed_credentials`, and the gate's stash write and retire (fault points around the store's) |
//! | [`verdict`] | the per-thread active-read verdict: `_record_active_verdict`, `_with_active_verdict`, `_active_verdict`, `_active_keychain_unavailable`, `_active_read_unreadable`, `_active_read_degraded` |
//! | [`identity`] | `_live_identity_matches`, `_is_default_login_from_another_profile`, `_resolved_matches_slot_identity`, `_lineage_key` |
//! | [`guards`] | the capture guards: `_reject_identity_drift_since_verify`, `_reject_credential_drift_since_verify`, `_reject_foreign_credential_capture`, `_reject_live_api_key_capture`, `_reject_cross_kind_collision` |
//! | [`slots`] | renumbering: `swap_accounts`, `_read_backup_or_abort`, `_swap_accounts_locked`, `_delete_config_backup`, `_discard_staging`, `_stage_overlap_material`, `_swap_session_dirs`, `_rollback_swap`, `move_account`, `_relocate_locked` |
//! | [`usage`] | usage and plan glue: `usage_entries_by_account`, `_subscription_store`, `_stored_subscription_plans`, `_plans_for_pass`, `refresh_subscription_plans`, `_collect_subscription_plans`, `accounts_snapshot`, `usage_fetch_stamps`, `usage_by_account` (stub), `set/clear_poll_policy_inputs`, `_poll_policy_inputs`, `_usage_settings`, `_probe_options` |
//! | [`policy`] | per-account policy: `switchable_account_numbers`, `_disabled_from_data`, `USER_ACCOUNT_SETTINGS`, `_carried_settings`, `_policy_from_data`, `account_policies`, `is_account_disabled`, `disabled_account_numbers`, `_resolve_for_policy_write`, `set_account_threshold`, `set_account_priority`, `set_account_disabled`, `account_kind_for`, and the fallback account (below) |
//!
//! Slices 1 and 2 cover `switcher.py` up to `add_account` (line ~4,228);
//! some later-defined methods (roster lookups, the session-profile lifecycle)
//! came early with slice 1. Later slices must not port any of these again.
//! The network calls go through `post_refresh` and
//! `fetch_oauth_profile` (the `oauth` field's [`OAuthClient`]),
//! which the test suite replaces.
//!
//! ## Fallback accounts
//!
//! A fallback account is modelled exactly on `disabled`: the `sequence.json`
//! record carries `"fallback": true`, absent when off, and `fallback` is one of
//! [`Switcher::USER_ACCOUNT_SETTINGS`] so it survives a re-login.
//! [`Switcher::primary_switchable_account_numbers`] is the rotation without
//! fallback accounts; a disabled fallback account is simply disabled.
//!
//! ## Not yet ported (later slices)
//!
//! Each name below is either absent or declared with a body that returns
//! [`Error::Switch`]`("not yet ported: <name>")`:
//!
//! - Declared as stubs in [`usage`]: `_build_accounts_info`,
//!   `_collect_usage_entries` and `_usage_by_account` (behind
//!   `usage_by_account`). `usage_entries_by_account`,
//!   `refresh_subscription_plans` and `accounts_snapshot` are ported but
//!   return that error until `_build_accounts_info` lands.
//! - Absent: `add_account` (line ~4,228) and everything after it in
//!   `switcher.py`: `add_account_from_token`, `login_account`,
//!   `remove_account`, `purge`, `switch`, `switch_to`, `_perform_switch`,
//!   `list_accounts`, `status`, `_select_best_switchable`,
//!   `_fetch_active_usage`, `_fetch_account_usage`, `_plans_after_fetch`,
//!   and the rest of the usage collector.
//! - `__init__` state only the usage collector reads: `_provenance_warned`
//!   and `_probe_verdicts` (keyed by [`identity::LineageKey`]). They arrive
//!   with `_fetch_active_usage`.
//! - `__init__`'s `setup_logging` (the CLI's job) and `run_migrations` (the
//!   `migrations` module is not ported) are not run by [`Switcher::new`].

pub mod console;
pub mod credentials_io;
pub mod files;
pub mod format;
pub mod grant;
pub mod guards;
pub mod identity;
pub mod policy;
pub mod roster;
pub mod sessions;
pub mod slots;
pub mod unclaimed;
pub mod usage;
pub mod verdict;

#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread::ThreadId;

use crate::credentials::{ActiveCredentials, BackupLayout, CredentialStore};
use crate::oauth::OAuthClient;
use crate::paths::{backup_root, legacy_backup_root, migrate_legacy_backup_dir};
use crate::settings::UsageSettings;
use crate::usage_store::UsageStore;
use crate::{Env, Error, Result};

pub use console::Console;
pub use format::{ERROR_NOTES, SENTINEL_NOTES, TOKEN_PLACEHOLDER_DOMAIN};
pub use usage::{AccountInfoRow, PollInputs};

/// `settings.json` and `settings.local.json` modification times: the key the
/// settings-derived caches are reloaded on.
type SettingsStamp = (Option<std::time::SystemTime>, Option<std::time::SystemTime>);

/// Service under which the legacy `keyring` library stored per-account backups
/// on macOS (kept for the one-time keyring-to-security migration and purge's
/// sweep of items it left behind).
pub const KEYRING_SERVICE: &str = "claude-code";

/// Setup-tokens are inference-only server-side; wider scopes trigger 403s on
/// profile endpoints. Matches Claude Code's `CLAUDE_CODE_OAUTH_TOKEN` path.
pub const SETUP_TOKEN_SCOPES: &[&str] = crate::oauth::SETUP_TOKEN_SCOPES;

/// Delay between successive usage-request launches in one collect pass, so N
/// accounts never burst the shared usage endpoint from one IP in the same
/// instant (request hygiene; issue #85).
pub const FETCH_STAGGER_S: f64 = 0.25;

/// Slack allowed between two slots' reset instants before the lockstep
/// heuristic stops calling them the same window. The two slots are read by two
/// separate usage requests, and the endpoint serialises one shared boundary
/// with sub-second jitter across them (issue #161 saw the same 5h reset come
/// back as `...:00.129393` and `...:00.340384`). A few seconds covers the
/// stagger and a collect pass's latency spread; it cannot merge two real
/// accounts, whose windows would have to coincide on the 5h and the 7d
/// boundary to within that slack.
pub const LOCKSTEP_RESET_TOLERANCE_S: f64 = 5.0;

/// The multi-account switcher for Claude Code.
///
/// One per process (the credential store's Keychain capability state is per
/// process). Every method reads the machine through [`Switcher::env`].
pub struct Switcher {
    pub env: Env,
    /// A person runs this command at a terminal and can answer a system
    /// prompt. Only the macOS Keychain migration reads it.
    pub interactive: bool,
    pub backup_dir: PathBuf,
    pub sequence_file: PathBuf,
    pub configs_dir: PathBuf,
    pub credentials_dir: PathBuf,
    /// cswap's account lock ([`crate::locking::FileLock`]): switch, swap,
    /// move and every backup persist take it. Not reentrant.
    pub lock_file: PathBuf,
    /// Where `print()` output goes, and how it is styled.
    pub console: Console,
    pub(crate) store: CredentialStore,
    pub(crate) usage_store: UsageStore,
    /// The settings file's switch lines and models, reloaded only when it
    /// changes (see [`Switcher::poll_policy_inputs`]).
    poll_inputs_cache: Mutex<Option<(SettingsStamp, PollInputs)>>,
    /// A hosted auto engine's pinned lines (see
    /// [`Switcher::set_poll_policy_inputs`]).
    poll_inputs_override: Mutex<Option<PollInputs>>,
    usage_settings_cache: Mutex<Option<(SettingsStamp, UsageSettings)>>,
    /// The token and profile endpoints.
    pub(crate) oauth: OAuthClient,
    /// The active read's verdict, per thread (see [`verdict`]).
    active_verdicts: Mutex<HashMap<ThreadId, ActiveCredentials>>,
    #[cfg(test)]
    pub(crate) faults: testkit::FaultHook,
    #[cfg(test)]
    pub(crate) hooks: testkit::Hooks,
}

impl std::fmt::Debug for Switcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Switcher")
            .field("backup_dir", &self.backup_dir)
            .finish_non_exhaustive()
    }
}

impl Switcher {
    /// A switcher over `env`'s backup root.
    ///
    /// Migrates a legacy `~/.claude-swap-backup` to the XDG path on
    /// Linux/WSL first, before anything writes to the new location (a no-op
    /// on macOS/Windows, where the two are the same). A genuine collision is
    /// an error. Creates nothing else: directories appear on the first write
    /// ([`Switcher::setup_directories`]).
    pub fn new(env: Env, console: Console, interactive: bool) -> Result<Self> {
        let backup_dir = backup_root(&env);
        if migrate_legacy_backup_dir(&env, &backup_dir)? {
            console.err_line(&format!(
                "claude-swap: migrated data from {} to {}",
                legacy_backup_root(&env).display(),
                backup_dir.display()
            ));
        }
        Ok(Self::at(env, console, interactive, backup_dir))
    }

    /// A switcher over an explicit backup root, with no migration.
    pub fn at(env: Env, console: Console, interactive: bool, backup_dir: PathBuf) -> Self {
        let layout = BackupLayout::under(&backup_dir);
        let oauth = OAuthClient::new(&env);
        Switcher {
            store: CredentialStore::new(env.clone(), layout.clone()),
            usage_store: UsageStore::new(&env, &backup_dir.join("cache")),
            sequence_file: layout.sequence_file,
            configs_dir: layout.configs_dir,
            credentials_dir: layout.credentials_dir,
            lock_file: backup_dir.join(".lock"),
            backup_dir,
            env,
            interactive,
            console,
            poll_inputs_cache: Mutex::new(None),
            poll_inputs_override: Mutex::new(None),
            usage_settings_cache: Mutex::new(None),
            oauth,
            active_verdicts: Mutex::new(HashMap::new()),
            #[cfg(test)]
            faults: testkit::FaultHook::default(),
            #[cfg(test)]
            hooks: testkit::Hooks::default(),
        }
    }

    /// The credential store (active credential and per-slot backups).
    pub fn store(&self) -> &CredentialStore {
        &self.store
    }

    /// The usage store (`cache/usage.json`).
    pub fn usage_store(&self) -> &UsageStore {
        &self.usage_store
    }

    /// Epoch seconds now, from the environment's clock.
    pub(crate) fn now(&self) -> f64 {
        crate::oauth::epoch_secs(self.env.clock.now())
    }

    /// POST a refresh grant (the token endpoint, bounded by
    /// [`crate::oauth::REFRESH_TIMEOUT`]).
    pub(crate) fn post_refresh(&self, credentials: &str) -> crate::oauth::RefreshOutcome {
        #[cfg(test)]
        if let Some(hook) = self.hooks.refresh() {
            return hook(credentials);
        }
        self.oauth
            .try_refresh_oauth_credentials(credentials, crate::oauth::REFRESH_TIMEOUT)
    }

    /// Resolve an access token to its account identity (advisory: `None`
    /// is "unresolvable").
    pub(crate) fn fetch_oauth_profile(&self, access_token: &str) -> Option<crate::oauth::Identity> {
        #[cfg(test)]
        if let Some(hook) = self.hooks.profile() {
            return hook(access_token);
        }
        self.oauth.fetch_oauth_profile(access_token)
    }

    /// Take cswap's account lock (10 s wait, [`Error::Lock`] when held).
    pub(crate) fn account_lock(&self) -> Result<crate::locking::FileLock> {
        self.fault(Fault::AccountLock)?;
        crate::locking::FileLock::hold(&self.env, &self.lock_file, crate::locking::DEFAULT_TIMEOUT)
    }

    /// The test suite's fault injection point; nothing in production.
    #[cfg(test)]
    pub(crate) fn fault(&self, at: Fault<'_>) -> Result<()> {
        self.faults.fire(at)
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) fn fault(&self, _at: Fault<'_>) -> Result<()> {
        Ok(())
    }
}

/// Points where the test suite injects failures (Python's suite monkeypatches
/// the methods themselves).
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // fields are read by the tests' matchers
pub(crate) enum Fault<'a> {
    WriteAccountCredentials {
        account_num: &'a str,
        email: &'a str,
    },
    DeleteAccountCredentialsStrict {
        account_num: &'a str,
        email: &'a str,
    },
    WriteJson {
        path: &'a std::path::Path,
    },
    /// Taking the account lock; an error is what the take returns.
    AccountLock,
    /// Taking a slot's consume lock; an error reads as the lock being held.
    ConsumeLock {
        account_num: &'a str,
    },
    /// The switcher's strict backup read, before it reads.
    ReadAccountCredentialsEx {
        account_num: &'a str,
    },
    /// The session-profile invalidation after a backup write.
    PostBackupWrite {
        account_num: &'a str,
    },
    /// Writing an unclaimed-stash entry.
    WriteUnclaimed,
    /// Removing an unclaimed-stash entry.
    RemoveUnclaimed {
        entry_id: &'a str,
    },
}

/// The error for a method a later slice ports.
pub(crate) fn not_yet_ported(name: &str) -> Error {
    Error::Switch(format!("not yet ported: {name}"))
}
