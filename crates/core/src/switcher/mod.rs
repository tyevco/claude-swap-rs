//! The account switcher: the account roster (`sequence.json`), per-slot
//! backups, slot renumbering, per-account policy, and the glue between the
//! credential store, the usage store and session profiles. Ports
//! `switcher.py` (`ClaudeAccountSwitcher`).
//!
//! The Python class is about 9,100 lines. Method groups live in submodules,
//! each an `impl Switcher` block:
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
//! | [`usage`] | usage and plan glue: `usage_entries_by_account`, `_subscription_store`, `_stored_subscription_plans`, `_plans_for_pass`, `refresh_subscription_plans`, `_collect_subscription_plans`, `accounts_snapshot`, `usage_fetch_stamps`, `set/clear_poll_policy_inputs`, `_poll_policy_inputs`, `_usage_settings`, `_probe_options` |
//! | [`add`] | `add_account`, `add_account_from_token`, `remove_account` |
//! | [`login`] | `login_account`, `_store_sign_in`, `_OTHER_ACCOUNT_HINT` |
//! | [`refresh`] | `_fetch_active_usage`, `_resync_rotated_backup`, the `_provenance_warned` / `_probe_verdicts` state |
//! | [`collect`] | the usage collector: `_build_accounts_info`, `_static_usage_sentinel`, `_fetch_account_usage`, `_read_only_fetch`, `_run_usage_fetches`, `_collect_usage_entries`, `_active_login_replaced`, `_save_active_login`, `_slot_token_dead`, `_entry_token_dead`, `_plans_after_fetch`, `_replan_new_active`, `_usage_by_account` |
//! | [`select`] | `_warn_inert_models`, `_select_best_switchable` (with fallback accounts), `_duplicate_account_warnings`, `_lockstep_usage_warnings`, `_build_list_payload` |
//! | [`list`] | `list_accounts`, `_active_account_usage`, `_build_status_payload`, `status`, `_first_run_setup` |
//! | [`switch`] | `_switch_result_from_op`, `_switch_noop`, `switch` (with fallback accounts), `switch_to` |
//! | [`perform`] | the switch transaction: `_live_matches_slot_backup`, `_self_switch_action`, `_prefetch_live_identity`, `_classify_outgoing_credential`, `_attribute_live_credential`, `_verdict_without_identity`, `_stash_live_credential`, `_rescue_foreign_successor`, `_read_target_credentials`, `_perform_switch`, `_activate_stored_login`, `_print_switch_followup`, `SwitchTransaction.rollback` |
//! | [`purge`] | `_quarantined_history_files`, `purge` |
//! | [`history`] | Rust only: the switch-history record each switch appends, its trigger, and the fallback usage report ([`crate::switch_history`]) |
//! | [`policy`] | per-account policy: `switchable_account_numbers`, `_disabled_from_data`, `USER_ACCOUNT_SETTINGS`, `_carried_settings`, `_policy_from_data`, `account_policies`, `is_account_disabled`, `disabled_account_numbers`, `_resolve_for_policy_write`, `set_account_threshold`, `set_account_priority`, `set_account_disabled`, `account_kind_for`, and the fallback account (below) |
//!
//! `switcher.py` is ported whole. Every network call goes through
//! `post_refresh` / `post_refresh_with`, `fetch_oauth_profile`, `try_fetch_usage` (the `oauth` field's
//! [`OAuthClient`]) or `run_signin`, which the test suite replaces. None runs
//! under the store's lock; the active account's refresh POST is the one
//! request made under a lock (cswap's account lock and Claude Code's
//! credential locks, as Claude Code itself does; see [`refresh`]).
//!
//! Prompts (`input()`, `getpass`) read the [`Console`]'s input; end of input
//! at a confirmation reads as "no".
//!
//! ## Fallback accounts
//!
//! A fallback account is modelled exactly on `disabled`: the `sequence.json`
//! record carries `"fallback": true`, absent when off, and `fallback` is one of
//! [`Switcher::USER_ACCOUNT_SETTINGS`] so it survives a re-login.
//! [`Switcher::primary_switchable_account_numbers`] is the rotation without
//! fallback accounts; a disabled fallback account is simply disabled.
//! [`Switcher::select_best_switchable`] ranks the primaries first and falls
//! back to the fallback accounts only when no primary helps (see its doc);
//! `switch`'s rotation and its fresh-machine path do the same (see
//! [`switch`]). An explicit `switch_to` may always name a fallback account.
//!
//! ## Not ported here
//!
//! `__init__`'s `setup_logging` is the CLI's job, not [`Switcher::new`]'s.
//! [`Switcher::new`] runs [`crate::migrations::run_migrations`] last, as
//! `__init__` does; [`Switcher::at`] does not.

pub mod add;
pub mod collect;
pub mod console;
pub mod credentials_io;
pub mod files;
pub mod format;
pub mod grant;
pub mod guards;
pub mod history;
pub mod identity;
pub mod list;
pub mod login;
pub mod perform;
pub mod policy;
pub mod purge;
pub mod refresh;
pub mod roster;
pub mod select;
pub mod sessions;
pub mod slots;
pub mod switch;
pub mod unclaimed;
pub mod usage;
pub mod verdict;

#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread::ThreadId;
use std::time::Duration;

use crate::credentials::{ActiveCredentials, BackupLayout, CredentialStore};
use crate::oauth::OAuthClient;
use crate::paths::{backup_root, legacy_backup_root, migrate_legacy_backup_dir};
use crate::settings::UsageSettings;
use crate::usage_store::UsageStore;
use crate::{Env, Result};

pub use console::Console;
pub use format::{ERROR_NOTES, SENTINEL_NOTES, TOKEN_PLACEHOLDER_DOMAIN};
pub use perform::{Outgoing, Provenance, SelfSwitch, SwitchOp};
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
    /// `(slot, email, condition)` provenance warnings already logged, so a
    /// persistent condition warns once rather than every collect pass.
    pub(crate) provenance_warned: Mutex<HashSet<(String, String, String)>>,
    /// Definitive ownership verdicts per credential lineage (see
    /// [`Switcher::lineage_key`]): `true` when the profile endpoint affirmed
    /// the slot's account or this process's own refresh POST produced the
    /// lineage, `false` when it named another account.
    pub(crate) probe_verdicts: Mutex<HashMap<identity::LineageKey, bool>>,
    /// The gap between successive usage-request launches in one collect pass
    /// ([`FETCH_STAGGER_S`]; zero in tests).
    pub(crate) fetch_stagger: Duration,
    /// The trigger and detail a switch on this thread records in the
    /// switch history (see [`history`]); absent is `manual`.
    switch_reasons: Mutex<HashMap<ThreadId, (String, Option<String>)>>,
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
    /// an error. Then runs the pending one-time migrations
    /// ([`crate::migrations::run_migrations`]). Creates nothing else:
    /// directories appear on the first write ([`Switcher::setup_directories`]).
    pub fn new(env: Env, console: Console, interactive: bool) -> Result<Self> {
        let backup_dir = backup_root(&env);
        if migrate_legacy_backup_dir(&env, &backup_dir)? {
            console.err_line(&format!(
                "claude-swap: migrated data from {} to {}",
                legacy_backup_root(&env).display(),
                backup_dir.display()
            ));
        }
        let sw = Self::at(env, console, interactive, backup_dir);
        // Pending one-time data migrations (see [`crate::migrations`]): a
        // no-op on a fresh install and once recorded, and never an error.
        crate::migrations::run_migrations(&sw);
        Ok(sw)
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
            provenance_warned: Mutex::new(HashSet::new()),
            probe_verdicts: Mutex::new(HashMap::new()),
            fetch_stagger: Duration::from_secs_f64(FETCH_STAGGER_S),
            switch_reasons: Mutex::new(HashMap::new()),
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
        self.post_refresh_with(credentials, crate::oauth::REFRESH_TIMEOUT)
    }

    /// [`Switcher::post_refresh`] bounded by `timeout`.
    pub(crate) fn post_refresh_with(
        &self,
        credentials: &str,
        timeout: Duration,
    ) -> crate::oauth::RefreshOutcome {
        #[cfg(test)]
        if let Some(hook) = self.hooks.refresh() {
            return hook(credentials);
        }
        self.oauth
            .try_refresh_oauth_credentials(credentials, timeout)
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

    /// One usage request for an account (the usage endpoint, or the header
    /// probe for a setup-token account), with the usage-setting options of
    /// [`Switcher::probe_options`]. With `call.via_gate` an idle account's
    /// refresh goes through [`Switcher::consume_backup_grant`].
    pub(crate) fn try_fetch_usage(&self, call: &UsageCall<'_>) -> crate::oauth::UsageOutcome {
        #[cfg(test)]
        if let Some(hook) = self.hooks.usage() {
            return hook(self, call);
        }
        let gate = |n: &str, e: &str, snapshot: &str| self.consume_backup_grant(n, e, snapshot);
        let mut opts = self.probe_options(call.last_usage);
        if call.via_gate {
            opts.refresh_via = Some(&gate);
        }
        self.oauth.try_fetch_usage_for_account(
            call.account_num,
            call.email,
            call.credentials,
            call.is_active,
            opts,
        )
    }

    /// Run a sign-in through Claude Code in a scratch profile (see
    /// [`crate::signin::run`]).
    pub(crate) fn run_signin(
        &self,
        opts: &crate::signin::SignInOptions,
    ) -> Result<Option<crate::signin::SignIn>> {
        #[cfg(test)]
        if let Some(hook) = self.hooks.signin() {
            return hook(opts);
        }
        crate::signin::run(&self.env, &self.backup_dir, opts)
    }

    /// Take cswap's account lock (10 s wait, [`crate::Error::Lock`] when held).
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

/// One usage request, as [`Switcher::try_fetch_usage`] sends it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UsageCall<'a> {
    pub account_num: &'a str,
    pub email: &'a str,
    pub credentials: &'a str,
    /// Never refresh: the credential is the live login's or a live session's.
    pub is_active: bool,
    /// The account's stored reading (see [`Switcher::probe_options`]).
    pub last_usage: Option<&'a serde_json::Value>,
    /// Refresh an idle account through the consume gate.
    pub via_gate: bool,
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
    /// Writing the live (active) credential.
    WriteCredentials,
    /// Removing an unclaimed-stash entry.
    RemoveUnclaimed {
        entry_id: &'a str,
    },
}
