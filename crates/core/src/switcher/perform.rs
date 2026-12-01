//! The switch itself: who owns the live credential, and the locked
//! transaction that backs the outgoing account up and activates the target.
//! Ports `_live_matches_slot_backup`, `_self_switch_action`,
//! `_prefetch_live_identity`, `_classify_outgoing_credential`,
//! `_attribute_live_credential`, `_verdict_without_identity`,
//! `_stash_live_credential`, `_rescue_foreign_successor`,
//! `_read_target_credentials`, `_perform_switch`, `_activate_stored_login`,
//! `_print_switch_followup` and `SwitchTransaction.rollback`.
//!
//! Lock order and the no-network rule: [`Switcher::perform_switch`] does
//! everything that may touch the network (the live credential's identity
//! lookup, session-profile adoption) first, then takes cswap's account lock,
//! Claude Code's credential lock and its config lock, in that order. Under
//! them there is only local I/O, and a failure part-way restores the steps
//! already taken. The post-switch display runs after the locks are released,
//! so the collect pass inside it can take them again.

use serde_json::{Map, Value};

use super::Switcher;
use super::roster::{SequenceData, accounts_of, record_mut, record_of, str_field, touch};
use crate::claude_locks::{self, claude_config_lock, claude_credentials_lock};
use crate::credentials::{ActiveBackend, looks_like_api_key};
use crate::fsutil::{WriteOptions, atomic_write_text};
use crate::json_output::account_ref;
use crate::models::SwitchTransaction;
use crate::oauth::{self, Identity, credential_fingerprint};
use crate::paths::credentials_path;
use crate::session::scan_live_sessions;
use crate::{Error, Result};

/// The live credential as read before the locks, and the account its access
/// token resolved to (`_prefetch_live_identity`'s dict).
///
/// `resolved` is only trustworthy while the live bytes have not moved: the
/// classifier under the lock compares `live` against what it reads there
/// before using it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance {
    pub live: Option<String>,
    pub resolved: Option<Identity>,
}

/// What [`Switcher::perform_switch`] returns: the account left (`null` on a
/// fresh machine), the account landed on (both [`account_ref`]s, captured
/// under the lock), and warnings the JSON envelope carries.
#[derive(Debug, Clone, PartialEq)]
pub struct SwitchOp {
    pub from: Value,
    pub to: Value,
    pub warnings: Vec<String>,
}

/// What a switch that targets the already-active slot does
/// ([`Switcher::self_switch_action`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfSwitch {
    /// Live matches the slot's backup: nothing to do.
    Noop,
    /// Live diverged and its owner was resolved: run the full switch so the
    /// classifier can re-sync or preserve.
    Reconcile(Provenance),
    /// Live diverged but cannot be classified: an ordinary, silent no-op.
    NoopDiverged,
}

/// What the switch-time backup may do with the live credential
/// ([`Switcher::classify_outgoing_credential`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outgoing {
    OwnBytes,
    OwnFamily,
    OwnRotated,
    Foreign,
    ForeignSynced,
    Wiped,
    OauthAbsent,
    ApiKeyMismatch,
    Alien,
    KnownForeign,
    Unresolved,
}

impl Outgoing {
    /// The verdict's name, as the safety copy's `reason` records it.
    pub fn as_str(self) -> &'static str {
        match self {
            Outgoing::OwnBytes => "own-bytes",
            Outgoing::OwnFamily => "own-family",
            Outgoing::OwnRotated => "own-rotated",
            Outgoing::Foreign => "foreign",
            Outgoing::ForeignSynced => "foreign-synced",
            Outgoing::Wiped => "wiped",
            Outgoing::OauthAbsent => "oauth-absent",
            Outgoing::ApiKeyMismatch => "api-key-mismatch",
            Outgoing::Alien => "alien",
            Outgoing::KnownForeign => "known-foreign",
            Outgoing::Unresolved => "unresolved",
        }
    }
}

/// Same bytes, or the same refresh-token lineage.
fn same_lineage(a: &str, b: &str) -> bool {
    a == b || credential_fingerprint(a) == credential_fingerprint(b)
}

/// `float(v or 0)` for an `expiresAt`, or `None` when Python's `float()`
/// would not read it as an ordering (text, a list, a bool).
fn expiry_or_zero(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Some(0.0),
        Some(Value::String(s)) if s.is_empty() => Some(0.0),
        Some(Value::Array(a)) if a.is_empty() => Some(0.0),
        Some(Value::Object(o)) if o.is_empty() => Some(0.0),
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// An error that leaves a backup write undone without being a refusal: the
/// store or a lock failed.
fn is_store_fault(e: &Error) -> bool {
    matches!(
        e,
        Error::Io(_) | Error::Lock(_) | Error::ClaudeCodeLockTimeout(_)
    )
}

impl Switcher {
    /// Whether the live credential is provably the slot's stored lineage
    /// (same bytes or refresh-token fingerprint as its backup).
    ///
    /// Makes the self-switch no-op provenance-aware: it is only safe when
    /// live state matches what the slot holds. An unreadable or empty live
    /// credential answers true (keep the no-op: forcing a switch on missing
    /// evidence would fail later anyway).
    pub fn live_matches_slot_backup(&self, slot: &str, email: &str) -> bool {
        let Some(live) = self.read_credentials().filter(|l| !l.is_empty()) else {
            return true;
        };
        let backup = self.read_account_credentials(slot, email);
        if backup.is_empty() {
            return false;
        }
        same_lineage(&live, &backup)
    }

    /// How to treat a switch that targets the already-active slot.
    ///
    /// [`SelfSwitch::NoopDiverged`] keeps the exact behaviour from before
    /// provenance checks: an ordinary already-active no-op, silent, since
    /// endpoint trouble must never surface on this path. Leaving everything
    /// untouched is also the safe write: activating the stored backup over
    /// an unverified live credential could replace a freshly rotated token
    /// with its consumed ancestor.
    pub fn self_switch_action(&self, slot: &str, email: &str) -> SelfSwitch {
        if self.live_matches_slot_backup(slot, email) {
            return SelfSwitch::Noop;
        }
        let provenance = self.prefetch_live_identity();
        if provenance.resolved.is_none() {
            log::info!(
                "Live credential diverges from Account-{slot}'s stored backup and ownership \
                 could not be verified; self-switch left everything untouched."
            );
            return SelfSwitch::NoopDiverged;
        }
        SelfSwitch::Reconcile(provenance)
    }

    /// Resolve the live credential's owner BEFORE the locks are taken.
    ///
    /// The switch-time backup copies the live credential into the slot named
    /// by `~/.claude.json`: two files with independent writers. When they
    /// agree (bytes or lineage match the slot's backup) no network is
    /// needed. When they diverge only the profile endpoint can say whose
    /// token the live bytes are (the credential carries no identity), and
    /// "no network under a lock" puts that call here.
    pub fn prefetch_live_identity(&self) -> Provenance {
        let mut result = Provenance::default();
        let Some(live) = self.read_credentials() else {
            log::debug!("Pre-lock live credential read failed");
            return result;
        };
        result.live = Some(live.clone());
        if live.is_empty() {
            return result;
        }
        let Some((email, org)) = self.get_current_account() else {
            return result;
        };
        let data = self.get_sequence_data().ok().flatten().unwrap_or_default();
        let Some(slot) = Self::find_account_slot(&data, &email, &org) else {
            return result;
        };
        let backup = self.read_account_credentials(&slot, &email);
        if backup == live || credential_fingerprint(&backup) == credential_fingerprint(&live) {
            return result; // provenance already established locally
        }
        let Some(access_token) = oauth::extract_access_token(&live) else {
            return result; // raw API key or garbled JSON: nothing to resolve
        };
        result.resolved = self.fetch_oauth_profile(&access_token);
        result
    }

    /// Decide what the switch-time backup may do with the live credential.
    /// Returns the verdict and, for [`Outgoing::Foreign`] and
    /// [`Outgoing::ForeignSynced`], the slot it belongs to:
    ///
    /// - `OwnBytes`: byte-identical to the slot's backup; nothing to capture.
    /// - `OwnFamily`: same refresh-token lineage (access token rotated); back
    ///   up normally.
    /// - `OwnRotated`: full rotation, but the profile endpoint resolved the
    ///   live token to this slot's identity; back up normally (the re-sync
    ///   that keeps slots alive across Claude Code's refresh-token
    ///   rotations).
    /// - `Foreign`: uuid-positively another managed slot's, holding a
    ///   different lineage; backing it up here would destroy this slot's only
    ///   refresh token (issue #117). Preserved in a safety copy, never
    ///   written into any slot: identity proves ownership, not freshness.
    /// - `ForeignSynced`: another slot's backup already holds this lineage,
    ///   either because the identity resolved to that slot or because it
    ///   could not be resolved and the backups were compared instead
    ///   ([`Switcher::verdict_without_identity`]). Nothing to preserve,
    ///   nothing may be written.
    /// - `Wiped`: an OAuth blob whose tokens are all empty, which is Claude
    ///   Code's `invalid_grant` reaction (observed on 2.1.181). Never written
    ///   into a slot, nothing worth preserving.
    /// - `OauthAbsent`: the live store has no `claudeAiOauth` at all while
    ///   the slot's backup does (an API key in the live position, or an item
    ///   left holding only `mcpOAuth`; issue #383). The same loss as `Wiped`,
    ///   one step earlier. Never written into a slot.
    /// - `ApiKeyMismatch`: the outgoing slot is an API-key slot, the live
    ///   bytes are not a key, and the verdict would have copied them in.
    ///   Claude Code keeps MCP sign-ins in the OAuth item while a key is
    ///   active, and a login can survive the best-effort clear. Never written
    ///   into the slot; a login among them is preserved.
    /// - `Alien`: a structurally complete identity (uuid, email and
    ///   organization) matching no managed slot. Preserved.
    /// - `KnownForeign`: the lookup failed now, but a collect pass in this
    ///   process already condemned this exact lineage. Routed like `Alien`,
    ///   so a transient failure cannot let the fail-open backup poison the
    ///   slot with bytes already proven foreign.
    /// - `Unresolved`: a mismatch whose owner could not be established, or
    ///   only partially (a response missing email or organization is
    ///   indistinguishable from schema drift), and no other slot's backup
    ///   holds it. The caller falls back to the plain backup: the identity
    ///   lookup is advisory, and endpoint state must never decide whether a
    ///   switch completes.
    pub fn classify_outgoing_credential(
        &self,
        current_account: &str,
        current_email: &str,
        original_creds: &str,
        provenance: &Provenance,
        data: &SequenceData,
    ) -> (Outgoing, Option<String>) {
        let (kind, foreign_slot) = self.attribute_live_credential(
            current_account,
            current_email,
            original_creds,
            provenance,
            data,
        );
        let slot_is_api_key =
            record_of(data, current_account).is_some_and(|r| str_field(r, "kind") == "api_key");
        if matches!(
            kind,
            Outgoing::OwnFamily | Outgoing::OwnRotated | Outgoing::Unresolved
        ) && slot_is_api_key
            && !looks_like_api_key(Some(original_creds))
        {
            return (Outgoing::ApiKeyMismatch, None);
        }
        (kind, foreign_slot)
    }

    /// The ownership half of [`Switcher::classify_outgoing_credential`]:
    /// whose bytes the live credential holds, before the outgoing slot's
    /// kind has its say.
    fn attribute_live_credential(
        &self,
        current_account: &str,
        current_email: &str,
        original_creds: &str,
        provenance: &Provenance,
        data: &SequenceData,
    ) -> (Outgoing, Option<String>) {
        let backup = self.read_account_credentials(current_account, current_email);
        if !backup.is_empty() && backup == original_creds {
            return (Outgoing::OwnBytes, None);
        }
        if !backup.is_empty()
            && credential_fingerprint(&backup) == credential_fingerprint(original_creds)
        {
            return (Outgoing::OwnFamily, None);
        }
        let live_oauth = oauth::extract_oauth_data(original_creds);
        if let Some(live) = &live_oauth {
            let has = |k: &str| live.get(k).is_some_and(oauth::truthy);
            if !(has("accessToken") || has("refreshToken")) {
                return (Outgoing::Wiped, None);
            }
        }
        if live_oauth.is_none()
            && !backup.is_empty()
            && oauth::extract_oauth_data(&backup).is_some_and(|o| !o.is_empty())
        {
            // Only the asymmetry (nothing to preserve live, a refresh token
            // to lose in the slot) is the destruction case.
            return (Outgoing::OauthAbsent, None);
        }
        let resolved = match &provenance.resolved {
            Some(r) if provenance.live.as_deref() == Some(original_creds) => r,
            _ => {
                let fp = credential_fingerprint(original_creds).unwrap_or_default();
                if self.probe_verdict(current_account, current_email, &fp) == Some(false) {
                    return (Outgoing::KnownForeign, None);
                }
                return self.verdict_without_identity(current_account, original_creds, data);
            }
        };
        let r_email = resolved.email.clone().unwrap_or_default();
        let r_org = resolved.organization_uuid.clone().unwrap_or_default();
        let r_uuid = resolved.uuid.trim().to_owned();
        let uuid_of = |num: &str| {
            record_of(data, num)
                .map(|r| str_field(r, "uuid").trim().to_owned())
                .unwrap_or_default()
        };
        // Outgoing-slot uuid first: robust to a partial response (a drifted
        // schema may drop email or organization) and to a changed email. The
        // organization must agree only when both sides record one.
        let own_uuid = uuid_of(current_account);
        let own_org = record_of(data, current_account)
            .map(|r| str_field(r, "organizationUuid").to_owned())
            .unwrap_or_default();
        if !r_uuid.is_empty()
            && !own_uuid.is_empty()
            && r_uuid == own_uuid
            && (r_org.is_empty() || own_org.is_empty() || r_org == own_org)
        {
            return (Outgoing::OwnRotated, None);
        }
        let mut slot = if r_email.is_empty() {
            None
        } else {
            Self::find_account_slot(data, &r_email, &r_org)
        };
        if let Some(s) = &slot
            && !r_uuid.is_empty()
        {
            // An email+org match with a conflicting uuid is a different
            // account wearing a recycled email.
            let stored = uuid_of(s);
            if !stored.is_empty() && stored != r_uuid {
                slot = None;
            }
        }
        if slot.is_none() && !r_uuid.is_empty() {
            // The account uuid (org-scoped), in case the slot's stored email
            // is stale or synthesized (an add-token placeholder).
            slot = accounts_of(data).and_then(|accounts| {
                accounts
                    .iter()
                    .find(|(_, acct)| {
                        acct.get("uuid").and_then(Value::as_str) == Some(r_uuid.as_str())
                            && acct
                                .get("organizationUuid")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                == r_org
                    })
                    .map(|(num, _)| num.clone())
            });
        }
        let Some(slot) = slot else {
            // A positive "alien" needs a structurally complete identity; a
            // partial one fails open like any other lookup degradation.
            if !r_email.is_empty() && resolved.organization_uuid.is_some() {
                return (Outgoing::Alien, None);
            }
            return self.verdict_without_identity(current_account, original_creds, data);
        };
        if slot == current_account {
            return (Outgoing::OwnRotated, None);
        }
        // A cross-slot attribution must be uuid-positive: an email+org match
        // against a slot with no recorded uuid is not evidence enough to name
        // that slot in user output.
        if r_uuid.is_empty() || uuid_of(&slot) != r_uuid {
            return (Outgoing::Alien, None);
        }
        let foreign_email = record_of(data, &slot)
            .map(|r| str_field(r, "email").to_owned())
            .unwrap_or_default();
        let foreign_backup = self.read_account_credentials(&slot, &foreign_email);
        if !foreign_backup.is_empty() && same_lineage(&foreign_backup, original_creds) {
            return (Outgoing::ForeignSynced, Some(slot));
        }
        (Outgoing::Foreign, Some(slot))
    }

    /// The verdict when the live credential's owner could not be resolved:
    /// `ForeignSynced` when another slot's backup already holds it, else
    /// `Unresolved`.
    ///
    /// `~/.claude.json` can name one slot while the live store holds
    /// another's login: at startup Claude Code (read in 2.1.322 and 2.1.332)
    /// can rewrite `oauthAccount` from the token that process holds, so a
    /// host signed in to a different account relabels the shared config, and
    /// the identity lookup has no answer once the live access token has
    /// expired (a 401, as reported in #565). Backing the login up into the
    /// labelled slot would replace that slot's own login with a second copy
    /// of one another slot already stores.
    ///
    /// Reached only after the outgoing slot's own backup differs, so a match
    /// here is on another slot alone. A match says where the login is
    /// already stored, not whose it is, so it is consulted only when the
    /// lookup gave no answer. An absent or unreadable backup is no match.
    fn verdict_without_identity(
        &self,
        current_account: &str,
        original_creds: &str,
        data: &SequenceData,
    ) -> (Outgoing, Option<String>) {
        let fingerprint = credential_fingerprint(original_creds);
        for (num, account) in accounts_of(data).into_iter().flatten() {
            if num == current_account {
                continue;
            }
            let email = account
                .get("email")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let backup = self.read_account_credentials(num, email);
            if !backup.is_empty()
                && (backup == original_creds || credential_fingerprint(&backup) == fingerprint)
            {
                return (Outgoing::ForeignSynced, Some(num.clone()));
            }
        }
        (Outgoing::Unresolved, None)
    }

    /// Preserve an unowned live credential before it is overwritten; returns
    /// the safety copy's id.
    ///
    /// Fails loudly: a written safety copy is the licence to overwrite the
    /// live store (the bytes may be the only copy of some account's refresh
    /// token). The logged evidence doubles as instrumentation for whatever
    /// wrote the credential.
    pub(crate) fn stash_live_credential(
        &self,
        original_creds: &str,
        reason: &str,
        current_account: &str,
        resolved: Option<&Identity>,
    ) -> Result<String> {
        let creds_mtime = std::fs::metadata(credentials_path(&self.env))
            .and_then(|m| m.modified())
            .ok()
            .map(|t| {
                chrono::DateTime::<chrono::Utc>::from(t)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string()
            });
        let live_oauth_account = self
            .read_json(&self.claude_config_path())
            .and_then(|c| c.get("oauthAccount").cloned())
            .unwrap_or(Value::Null);
        let mut context = Map::new();
        context.insert("reason".into(), reason.into());
        context.insert("configSlot".into(), current_account.into());
        context.insert(
            "fingerprint".into(),
            credential_fingerprint(original_creds).map_or(Value::Null, Value::String),
        );
        context.insert("liveOauthAccount".into(), live_oauth_account);
        context.insert(
            "resolvedIdentity".into(),
            resolved
                .and_then(|r| serde_json::to_value(r).ok())
                .unwrap_or(Value::Null),
        );
        context.insert(
            "credentialsMtime".into(),
            creds_mtime.clone().map_or(Value::Null, Value::String),
        );
        let entry_id = self.write_unclaimed_credential(original_creds, context)?;
        log::warn!(
            "Live credential does not belong to Account-{current_account} ({reason}): stashed \
             as {entry_id} (credentials mtime {}). Something outside cswap rewrote the live \
             login after the last switch.",
            creds_mtime.as_deref().unwrap_or("unknown")
        );
        Ok(entry_id)
    }

    /// Advance the owning slot's backup when the displaced live credential
    /// is its newer generation. Returns whether the backup was written.
    ///
    /// The `Foreign` verdict is uuid-positive ownership by `foreign_slot`,
    /// whose stored lineage differs. Ownership alone never licenses a write
    /// (the live bytes could be older, or another machine's; #117). The
    /// generation order (`expiresAt` moves forward on every refresh and
    /// login) supplies the rest: when the live access token was issued after
    /// the stored one, the stored refresh token is the consumed predecessor,
    /// and keeping it strands the slot while its valid successor sits in the
    /// safety copy. That is what a rotation under a stale `~/.claude.json`
    /// label produces (#489).
    ///
    /// Strictly newer and a full token pair only; equal, older, unreadable or
    /// partial leaves the backup alone, as does a stored login with no expiry
    /// to compare (a setup token). The caller has already written the safety
    /// copy. Called inside the switch's locks. Store and lock faults answer
    /// false; a refusal from the write propagates.
    pub fn rescue_foreign_successor(
        &self,
        foreign_slot: &str,
        data: &SequenceData,
        original_creds: &str,
    ) -> Result<bool> {
        let live = oauth::extract_oauth_data(original_creds).unwrap_or_default();
        let present = |o: &Map<String, Value>, k: &str| o.get(k).is_some_and(oauth::truthy);
        if !(present(&live, "accessToken") && present(&live, "refreshToken")) {
            return Ok(false);
        }
        let email = record_of(data, foreign_slot)
            .map(|r| str_field(r, "email").to_owned())
            .unwrap_or_default();
        let (backup, unreadable) = self.read_account_credentials_ex(foreign_slot, &email, false);
        if unreadable {
            return Ok(false);
        }
        let stored = oauth::extract_oauth_data(&backup).unwrap_or_default();
        let stored_exp = stored.get("expiresAt");
        let has_login = present(&stored, "accessToken") || present(&stored, "refreshToken");
        if has_login && !stored_exp.is_some_and(|v| v.is_number()) {
            // No expiry to compare (a setup token carries none): it cannot
            // be shown to be the older generation. A backup holding no login
            // at all has nothing to lose and is advanced below.
            return Ok(false);
        }
        let (Some(live_exp), Some(stored_exp)) = (
            expiry_or_zero(live.get("expiresAt")),
            expiry_or_zero(stored_exp),
        ) else {
            return Ok(false);
        };
        if live_exp <= stored_exp {
            return Ok(false);
        }
        match self.write_account_credentials(foreign_slot, &email, original_creds) {
            Ok(()) => {
                log::info!(
                    "Resynced account {foreign_slot}'s backup to its newer live credential \
                     (found under another account's config label; the safety copy is kept)."
                );
                Ok(true)
            }
            Err(e) if is_store_fault(&e) => {
                log::warn!(
                    "Could not advance account {foreign_slot}'s backup to its newer live \
                     credential; the safety copy keeps it: {e}"
                );
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// The switch target's stored credential, or an [`Error::Switch`] naming
    /// why there is none. A backup behind a locked Keychain is "unreadable",
    /// not "absent": re-adding it would needlessly burn the stored grant.
    pub fn read_target_credentials(&self, account_num: &str, email: &str) -> Result<String> {
        let (creds, unreadable) = self.read_account_credentials_ex(account_num, email, false);
        if !creds.is_empty() {
            return Ok(creds);
        }
        if unreadable {
            return Err(Error::Switch(format!(
                "Account-{account_num}'s backup is in the macOS Keychain but it is unreadable \
                 right now (locked or no GUI session). Retry from a GUI terminal; do not re-add."
            )));
        }
        Err(Error::Switch(format!(
            "Account-{account_num} has no stored credentials. Re-add with: cswap --add-account \
             --slot {account_num}"
        )))
    }

    /// The target's config backup, parsed, and its `oauthAccount`.
    fn read_target_config(
        &self,
        account_num: &str,
        email: &str,
    ) -> Result<(Map<String, Value>, Value)> {
        let text = self.read_account_config(account_num, email)?;
        if text.is_empty() {
            return Err(Error::Switch(format!(
                "Account-{account_num} has no stored config backup. Re-add with: cswap \
                 --add-account --slot {account_num}"
            )));
        }
        let config: Map<String, Value> = serde_json::from_str(&text)
            .map_err(|e| Error::Switch(format!("Invalid backup config: {e}")))?;
        let oauth_section = config
            .get("oauthAccount")
            .filter(|v| oauth::truthy(v))
            .cloned()
            .ok_or_else(|| Error::Switch("Invalid oauthAccount in backup".into()))?;
        Ok((config, oauth_section))
    }

    /// Splice `oauth_section` into the live `~/.claude.json`, keeping every
    /// other key; with no readable config, write the target's whole backup
    /// config, keeping a salvage copy of a torn one first.
    ///
    /// `read_json` answers `None` for an absent file and a torn one alike. A
    /// torn file is replaced on purpose (a machine being seeded by import,
    /// where the leftover file is noise, looks the same as a working install
    /// whose config just tore), so its bytes are copied aside first and the
    /// switch still lands. A valid but empty `{}` is readable and is spliced.
    fn splice_live_config(
        &self,
        config_path: &std::path::Path,
        oauth_section: &Value,
        target_config: &Map<String, Value>,
        emit_output: bool,
        warnings_out: &mut Vec<String>,
    ) -> Result<()> {
        let existing = if config_path.exists() {
            self.read_json(config_path)
        } else {
            None
        };
        match existing {
            Some(mut config) => {
                config.insert("oauthAccount".into(), oauth_section.clone());
                self.write_json(config_path, &config)
            }
            None => {
                if config_path.exists() {
                    self.salvage_unreadable(config_path, emit_output, warnings_out)?;
                }
                self.write_json(config_path, target_config)
            }
        }
    }

    /// Record the target as the active slot.
    fn record_active_slot(&self, data: &mut SequenceData, target: &str) -> Result<()> {
        data.insert(
            "activeAccountNumber".into(),
            Value::from(target.parse::<i64>().unwrap_or_default()),
        );
        touch(self, data);
        self.write_json(&self.sequence_file, data)
    }

    /// Undo a switch's completed steps, newest first. True when every step
    /// was undone. The config is restored by rename, never in place: a
    /// running Claude Code watches `~/.claude.json`, and a truncate-then-write
    /// shows it an empty file (#419).
    pub fn rollback_switch(&self, transaction: &SwitchTransaction) -> bool {
        let mut success = true;
        for step in transaction.rollback_order() {
            let undone = match step {
                "credentials_written" => self.write_credentials(&transaction.original_credentials),
                "config_written" => atomic_write_text(
                    &self.env,
                    &transaction.config_path,
                    &transaction.original_config,
                    WriteOptions::default(),
                ),
                "sequence_updated" => match self.get_sequence_data() {
                    Ok(Some(mut data)) if !data.is_empty() => {
                        data.insert(
                            "activeAccountNumber".into(),
                            Value::from(
                                transaction
                                    .original_account_num
                                    .parse::<i64>()
                                    .unwrap_or_default(),
                            ),
                        );
                        touch(self, &mut data);
                        self.write_json(&self.sequence_file, &data)
                    }
                    Ok(_) => Ok(()),
                    Err(e) => Err(e),
                },
                _ => Ok(()),
            };
            match undone {
                Ok(()) => log::info!("Rolled back step: {step}"),
                Err(e) => {
                    log::error!("Failed to rollback step {step}: {e}");
                    success = false;
                }
            }
        }
        success
    }

    /// The session-mode checks before a switch to `target`.
    ///
    /// Switching the default login to an account that also has a live
    /// session profile puts one refresh token in two config dirs: a warning.
    /// Once the profile has rotated past the backup, the backup is a consumed
    /// generation and activating it is certain to fail: refused. With
    /// nothing running against the profile, its credential is adopted into
    /// the backup first, so the switch activates the live generation; an
    /// adoption that cannot be decided while the profile is ahead refuses
    /// likewise.
    fn check_target_session(
        &self,
        target: &str,
        emit_output: bool,
        warnings_out: &mut Vec<String>,
    ) -> Result<()> {
        let pre_data = self.get_sequence_data()?.unwrap_or_default();
        let Some(record) = record_of(&pre_data, target) else {
            return Ok(());
        };
        let pre_email = str_field(record, "email");
        if pre_email.is_empty() {
            return Ok(());
        }
        let pre_org = str_field(record, "organizationUuid");
        let (sessions, unreadable) =
            scan_live_sessions(&self.env, &self.session_dir(target, pre_email));
        let pids: Vec<String> = sessions.iter().map(|s| s.pid.to_string()).collect();
        if !pids.is_empty() || unreadable > 0 {
            if self
                .session_profile_ahead(target, pre_email, pre_org)
                .is_some()
            {
                let who = if pids.is_empty() {
                    format!("{unreadable} session record(s) that could not be read")
                } else {
                    format!(
                        "a live session-mode Claude instance (PID {})",
                        pids.join(", ")
                    )
                };
                return Err(Error::Switch(format!(
                    "Account-{target} ({pre_email}) has {who}, and its session profile's \
                     credential has rotated past the stored backup: the backup is a consumed \
                     generation, and activating it would fail with invalid_grant on its first \
                     refresh. Exit the session (its credential is adopted into the backup once \
                     nothing runs against it), or switch to another account."
                )));
            }
            if !pids.is_empty() {
                let msg = format!(
                    "Account-{target} ({pre_email}) has a live session-mode Claude instance \
                     (PID {}). Running the same account as both the default login and a session \
                     can make one copy's token go stale if the server rotates it. If the session \
                     later fails to authenticate, exit it and re-run 'cswap run {target}'.",
                    pids.join(", ")
                );
                self.emit_warning(msg, emit_output, warnings_out);
            }
        } else {
            let adopted = self.adopt_session_credential(target, pre_email, pre_org)?;
            if adopted.is_none()
                && self
                    .session_profile_ahead(target, pre_email, pre_org)
                    .is_some()
            {
                return Err(Error::Switch(format!(
                    "Account-{target} ({pre_email}) has a session profile whose credential has \
                     rotated past the stored backup, and it could not be adopted into the \
                     backup: the profile's identity file (.claude.json) could not be read, or a \
                     Claude instance started against it just now. The backup is a consumed \
                     generation, and activating it would fail with invalid_grant on its first \
                     refresh. Re-login inside the profile ('cswap run {target}', then /login) so \
                     its identity is rewritten, or switch to another account."
                )));
            }
        }
        Ok(())
    }

    /// A warning on the console, or into the JSON envelope's `warnings`.
    fn emit_warning(&self, msg: String, emit_output: bool, warnings_out: &mut Vec<String>) {
        if emit_output {
            self.console.warning(&msg);
        } else {
            warnings_out.push(msg);
        }
    }

    /// Switch to `target_account`, as one transaction.
    ///
    /// Returns the account left and the one landed on, captured under the
    /// lock so callers never reconstruct them after the mutation. With
    /// `emit_output` false (JSON mode) no human output is printed (the
    /// live-session warning, the "Switched" line, the account list and the
    /// follow-up) and warnings ride back in [`SwitchOp::warnings`].
    ///
    /// `force_activate` writes the stored backup over the live login without
    /// backing the live one up first (recovery when the live login is stale,
    /// e.g. after an import). `provenance` is the caller's pre-lock identity
    /// lookup ([`Switcher::self_switch_action`]); without it the lookup runs
    /// here, before the locks, except under force, which never backs the
    /// live credential up.
    ///
    /// Under the locks: back the outgoing account up (only what provably
    /// belongs to it, see [`Switcher::classify_outgoing_credential`]), read
    /// the target's backup, write the live credential, replace only
    /// `oauthAccount` in `~/.claude.json`, and record the active slot. A
    /// failure after the first live write rolls the earlier steps back.
    /// Holding Claude Code's own locks means a mid-refresh Claude Code either
    /// finishes before the swap (the backup captures the rotated token) or
    /// re-checks after it and aborts, and the config splice cannot interleave
    /// with Claude Code's own config writes.
    ///
    /// A switch that changed the active account is appended to the switch
    /// history ([`crate::switch_history`]) after the locks are released,
    /// with this thread's trigger ([`Switcher::with_switch_reason`]).
    pub fn perform_switch(
        &self,
        target_account: &str,
        emit_output: bool,
        force_activate: bool,
        provenance: Option<Provenance>,
    ) -> Result<SwitchOp> {
        let op =
            self.perform_switch_inner(target_account, emit_output, force_activate, provenance)?;
        self.record_switch(&op);
        Ok(op)
    }

    fn perform_switch_inner(
        &self,
        target_account: &str,
        emit_output: bool,
        force_activate: bool,
        provenance: Option<Provenance>,
    ) -> Result<SwitchOp> {
        self.refuse_session_shell()?;
        let mut warnings_out = Vec::new();
        self.check_target_session(target_account, emit_output, &mut warnings_out)?;

        let provenance = match provenance {
            Some(p) => p,
            None if force_activate => Provenance::default(),
            None => self.prefetch_live_identity(),
        };

        let (from_ref, to_ref, target_email, target_org) = {
            let _account = self.account_lock()?;
            let _credentials = claude_credentials_lock(&self.env, claude_locks::DEFAULT_TIMEOUT)?;
            let _config = claude_config_lock(&self.env, claude_locks::DEFAULT_TIMEOUT)?;

            let mut data = self.get_sequence_data()?.unwrap_or_default();
            let target_email = record_of(&data, target_account)
                .and_then(|r| r.get("email").and_then(Value::as_str))
                .map(str::to_owned)
                .ok_or_else(|| {
                    Error::AccountNotFound(format!("Account-{target_account} does not exist"))
                })?;
            let to_ref = account_ref(target_account.parse().ok(), &target_email);
            let mut current_account = data
                .get("activeAccountNumber")
                .filter(|v| !v.is_null())
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                });
            let current_identity = self.get_current_account();
            if let Some((email, org)) = &current_identity {
                current_account = Self::find_account_slot(&data, email, org);
            }

            // Direct activation: no live login yet (e.g. right after
            // import), no tracked slot for the live one, or --force. Backing
            // up would either write slot-less backups or (force) poison the
            // stored backup with the stale login.
            let (Some(current_account), Some((current_email, _)), false) =
                (&current_account, &current_identity, force_activate)
            else {
                return self.activate_stored_login(
                    &mut data,
                    target_account,
                    current_identity.as_ref(),
                    current_account.as_deref(),
                    force_activate,
                    emit_output,
                    &mut warnings_out,
                );
            };
            let from_ref = account_ref(current_account.parse().ok(), current_email);
            let config_path = self.claude_config_path();

            let original_creds = self.read_credentials().ok_or_else(|| {
                Error::CredentialRead("Failed to read current credentials".into())
            })?;
            if original_creds.is_empty() {
                // An empty read (e.g. a macOS `security` timeout) must never
                // be written over the departing account's backup.
                return Err(Error::CredentialRead(
                    "Current account credential is empty (Keychain unreadable?); refusing to \
                     overwrite its backup"
                        .into(),
                ));
            }
            let original_config = match std::fs::read_to_string(&config_path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(Error::Config("Claude config file not found".into()));
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(Error::Config(
                        "Permission denied reading Claude config".into(),
                    ));
                }
                Err(e) => return Err(e.into()),
            };
            let mut transaction = SwitchTransaction {
                original_credentials: original_creds.clone(),
                original_config: original_config.clone(),
                original_account_num: current_account.clone(),
                original_email: current_email.clone(),
                config_path: config_path.clone(),
                completed_steps: Vec::new(),
            };

            let steps = self.switch_steps(
                &mut data,
                &mut transaction,
                SwitchStep {
                    current_account,
                    current_email,
                    target_account,
                    target_email: &target_email,
                    original_creds: &original_creds,
                    original_config: &original_config,
                    provenance: &provenance,
                    emit_output,
                },
                &mut warnings_out,
            );
            if let Err(e) = steps {
                log::error!("Switch failed: {e}, attempting rollback");
                if transaction.completed_steps.is_empty() {
                    return Err(e);
                }
                if self.rollback_switch(&transaction) {
                    log::info!("Rollback successful");
                    return Err(Error::Switch(format!(
                        "Switch failed and was rolled back: {e}"
                    )));
                }
                log::error!("Rollback failed!");
                return Err(Error::Switch(format!(
                    "Switch failed and rollback also failed: {e}. Manual recovery may be needed."
                )));
            }
            let target_org = record_of(&data, target_account)
                .map(|r| str_field(r, "organizationUuid").to_owned())
                .unwrap_or_default();
            (from_ref, to_ref, target_email, target_org)
        };

        // Locks released: the display may fetch, and its persist callbacks
        // may take the lock again. Display only, so a failure is a note.
        if emit_output {
            let p = &self.console.printer;
            self.console.line(&format!(
                "{} Account-{target_account} ({target_email})",
                p.accent("Switched to")
            ));
            if let Err(e) = self.list_accounts(false, false, None) {
                log::warn!("Post-switch usage display failed: {e}");
                self.console
                    .line(&p.dimmed("  (usage display unavailable — run `cswap --list` to retry)"));
            }
            self.console.line("");
            self.print_switch_followup();
            self.console.line("");
        }
        self.replan_new_active(target_account, &target_email, &target_org);
        Ok(SwitchOp {
            from: from_ref,
            to: to_ref,
            warnings: warnings_out,
        })
    }

    /// The locked body of a normal switch: steps 1 to 5. Steps that touch
    /// live state are recorded on `transaction` for the rollback.
    fn switch_steps(
        &self,
        data: &mut SequenceData,
        transaction: &mut SwitchTransaction,
        s: SwitchStep<'_>,
        warnings_out: &mut Vec<String>,
    ) -> Result<()> {
        let (current, email) = (s.current_account, s.current_email);
        // Step 1: back up the outgoing account. `~/.claude.json` says which
        // slot is active; only the classification says who owns the live
        // bytes (issue #117).
        let (kind, foreign_slot) =
            self.classify_outgoing_credential(current, email, s.original_creds, s.provenance, data);
        let resolved = s.provenance.resolved.as_ref();
        match kind {
            Outgoing::Foreign | Outgoing::Alien | Outgoing::KnownForeign => {
                // Positively not this slot's bytes: never into this slot,
                // never silently destroyed. The safety copy (which fails
                // loudly, before the live store is touched) is the licence
                // to proceed.
                self.stash_live_credential(s.original_creds, kind.as_str(), current, resolved)?;
                let foreign = foreign_slot.as_deref().unwrap_or_default();
                let msg = match kind {
                    Outgoing::Foreign
                        if self.rescue_foreign_successor(foreign, data, s.original_creds)? =>
                    {
                        format!(
                            "Credential ownership mismatch detected. The live credential belongs \
                             to Account-{foreign} and is newer than its stored backup, so \
                             Account-{foreign}'s backup was updated to it (a safety copy is \
                             kept). Nothing was written into Account-{current}."
                        )
                    }
                    Outgoing::Foreign => format!(
                        "Credential ownership mismatch detected. The live credential was \
                         preserved and was not written into Account-{current}. If \
                         Account-{foreign} later cannot authenticate, run: cswap login {foreign}"
                    ),
                    Outgoing::KnownForeign => format!(
                        "The live credential was previously identified as another account's. It \
                         was preserved and not written into Account-{current}. If the owning \
                         account later cannot authenticate, sign it in again with: cswap login"
                    ),
                    _ => format!(
                        "The live login does not match a managed account. It was preserved and \
                         not written into Account-{current}. If you need that account, add it \
                         with: cswap login"
                    ),
                };
                self.emit_warning(msg, s.emit_output, warnings_out);
            }
            Outgoing::ForeignSynced => {
                let foreign = foreign_slot.as_deref().unwrap_or_default();
                self.emit_warning(
                    format!(
                        "Credential ownership mismatch detected. The live credential already \
                         matches Account-{foreign}'s stored backup, so nothing was written into \
                         Account-{current}."
                    ),
                    s.emit_output,
                    warnings_out,
                );
            }
            Outgoing::ApiKeyMismatch => {
                // An item holding only MCP sign-ins is the ordinary state
                // while a key is active: log only. A login is preserved like
                // any other displaced login.
                let live_login = oauth::extract_oauth_data(s.original_creds).unwrap_or_default();
                let has_token = ["accessToken", "refreshToken"]
                    .iter()
                    .any(|k| live_login.get(*k).is_some_and(oauth::truthy));
                if has_token {
                    self.stash_live_credential(s.original_creds, kind.as_str(), current, resolved)?;
                    self.emit_warning(
                        format!(
                            "The live store holds a Claude login instead of Account-{current}'s \
                             API key. The stored key was kept and the login was preserved, not \
                             written into Account-{current}. If you need that account, add it \
                             with: cswap login"
                        ),
                        s.emit_output,
                        warnings_out,
                    );
                }
                self.write_account_config(current, email, s.original_config)?;
                log::info!(
                    "Backed up account {current} (config only; the live credentials are not an \
                     API key)"
                );
            }
            Outgoing::Wiped | Outgoing::OauthAbsent => {
                // Nothing to preserve live, and writing it would replace the
                // slot's only surviving refresh token. Config only.
                self.write_account_config(current, email, s.original_config)?;
                let cause = if kind == Outgoing::Wiped {
                    "The live credential's tokens were wiped (Claude Code clears them when a \
                     refresh is rejected)."
                } else {
                    "The live credential holds no Claude login (an API key, or an emptied \
                     credentials store)."
                };
                self.emit_warning(
                    format!(
                        "{cause} Account-{current}'s stored backup was kept. If the account \
                         cannot authenticate after switching back, run: cswap login {current}"
                    ),
                    s.emit_output,
                    warnings_out,
                );
            }
            Outgoing::Unresolved => {
                // Fail open: most such divergences are the account's own
                // rotation, and skipping the backup would leave the slot on a
                // consumed token. The `.prev` retention inside the write
                // cushions a wrong call. Log only: a warning would cry wolf.
                self.write_account_credentials(current, email, s.original_creds)?;
                self.write_account_config(current, email, s.original_config)?;
                log::info!(
                    "Backed up account {current} (lineage differs from the stored backup and \
                     ownership could not be verified)"
                );
            }
            Outgoing::OwnBytes => {
                self.write_account_config(current, email, s.original_config)?;
                log::info!("Backed up account {current} (config only; credentials unchanged)");
            }
            Outgoing::OwnFamily | Outgoing::OwnRotated => {
                self.write_account_credentials(current, email, s.original_creds)?;
                self.write_account_config(current, email, s.original_config)?;
                if kind == Outgoing::OwnRotated
                    && let Some(uuid) = resolved.map(|r| r.uuid.clone()).filter(|u| !u.is_empty())
                    && let Some(acct) = record_mut(data, current)
                    && str_field(acct, "uuid").is_empty()
                {
                    // The profile call proved the identity: backfill a
                    // missing slot uuid (add-token placeholder) while the
                    // roster is being rewritten anyway.
                    acct.insert("uuid".into(), Value::String(uuid));
                }
                log::info!("Backed up account {current}");
            }
        }

        // Step 2: the target's stored login.
        let target_creds = self.read_target_credentials(s.target_account, s.target_email)?;
        let (target_config, oauth_section) =
            self.read_target_config(s.target_account, s.target_email)?;

        // Step 3: the live credential.
        self.write_credentials(
            &self.prepare_credentials_for_activation(&target_creds, Some(s.original_creds)),
        )?;
        transaction.record_step("credentials_written");
        log::info!("Wrote target credentials");

        // Step 4: only `oauthAccount` in the live config.
        self.splice_live_config(
            &transaction.config_path,
            &oauth_section,
            &target_config,
            s.emit_output,
            warnings_out,
        )?;
        transaction.record_step("config_written");
        log::info!("Updated config file");

        // Step 5: the active slot.
        self.record_active_slot(data, s.target_account)?;
        transaction.record_step("sequence_updated");
        log::info!("Switched from account {current} to {}", s.target_account);
        Ok(())
    }

    /// Write a slot's stored login over the live one, without first backing
    /// the live one up into a slot.
    ///
    /// The direct activation of [`Switcher::perform_switch`], which says when
    /// it is taken; `cswap login` uses it to rewrite a renewed live login.
    /// The caller holds cswap's lock and Claude Code's credential and config
    /// locks, and passes what it read under them: the roster, the live
    /// identity, and that identity's slot, if any. The live credential this
    /// replaces is kept in a safety copy (it may be the only copy of an
    /// unmanaged login, or the fresher generation under `--force`), and a
    /// failure part-way restores the live store. Warnings are pushed onto
    /// `warnings_out` (kept there on failure too) and returned in the op.
    #[allow(clippy::too_many_arguments)]
    pub fn activate_stored_login(
        &self,
        data: &mut SequenceData,
        target_account: &str,
        current_identity: Option<&(String, String)>,
        current_account: Option<&str>,
        force_activate: bool,
        emit_output: bool,
        warnings_out: &mut Vec<String>,
    ) -> Result<SwitchOp> {
        let target_email = record_of(data, target_account)
            .and_then(|r| r.get("email").and_then(Value::as_str))
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::AccountNotFound(format!("Account-{target_account} does not exist"))
            })?;
        let to_ref = account_ref(target_account.parse().ok(), &target_email);
        let config_path = self.claude_config_path();
        // The account left: none on a fresh machine, an unnumbered ref for an
        // unmanaged live login, a numbered one under --force.
        let from_ref = match (current_identity, current_account) {
            (None, _) => Value::Null,
            (Some((email, _)), None) => account_ref(None, email),
            (Some((email, _)), Some(num)) => account_ref(num.parse().ok(), email),
        };
        let target_creds = self.read_target_credentials(target_account, &target_email)?;
        let (target_config, target_oauth) =
            self.read_target_config(target_account, &target_email)?;

        // Snapshot live state for the rollback, and for the composer: a wiped
        // or half-written ~/.claude.json can orphan a live credential whose
        // machine-shared MCP state must still be carried over (#135). An
        // unreadable credential fails fast rather than overwriting state with
        // no safety copy; "" means absent everywhere.
        let rollback_creds = self.read_credentials().ok_or_else(|| {
            Error::CredentialRead("Cannot snapshot live credentials before activation".into())
        })?;
        // On a fresh machine an empty live store has nothing to restore.
        let restore = (current_identity.is_some() || !rollback_creds.is_empty())
            .then(|| rollback_creds.clone());
        let rollback_config = if config_path.exists() {
            Some(std::fs::read_to_string(&config_path).map_err(|e| {
                Error::Config(format!(
                    "Cannot snapshot live config before activation: {e}"
                ))
            })?)
        } else {
            None
        };

        // This path skips the backup step, so the live credential it
        // replaces would have no surviving copy: stash it first. A failed
        // stash aborts, except under --force, which asked for the overwrite.
        if !rollback_creds.is_empty()
            && rollback_creds != target_creds
            && let Err(e) = self.stash_live_credential(
                &rollback_creds,
                "displaced-live-login",
                current_account.unwrap_or("unmanaged"),
                None,
            )
        {
            if !force_activate {
                return Err(Error::Switch(format!(
                    "Could not preserve the live credential before activation (safety-copy \
                         write failed: {e}); aborting rather than destroying it"
                )));
            }
            self.emit_warning(
                format!(
                    "Could not preserve the replaced live credential (safety-copy write \
                         failed: {e}) — proceeding because --force explicitly rewrites the live \
                         login."
                ),
                emit_output,
                warnings_out,
            );
        }

        let live = (!rollback_creds.is_empty()).then_some(rollback_creds.as_str());
        let mut creds_written = false;
        let mut config_written = false;
        let result = (|| -> Result<()> {
            self.write_credentials(&self.prepare_credentials_for_activation(&target_creds, live))?;
            creds_written = true;
            self.splice_live_config(
                &config_path,
                &target_oauth,
                &target_config,
                emit_output,
                warnings_out,
            )?;
            config_written = true;
            self.record_active_slot(data, target_account)
        })();
        if let Err(e) = result {
            if config_written
                && let Some(text) = &rollback_config
                && let Err(re) =
                    atomic_write_text(&self.env, &config_path, text, WriteOptions::default())
            {
                log::error!("Failed to rollback config: {re}");
            }
            if creds_written
                && let Some(restore) = &restore
                && let Err(re) = self.write_credentials(restore)
            {
                log::error!("Failed to rollback credentials: {re}");
            }
            return Err(e);
        }

        if force_activate && current_identity.is_some() {
            log::info!(
                "Activated account {target_account} (forced, backup of current login skipped)"
            );
        } else {
            log::info!("Activated account {target_account} (no prior live account)");
        }
        if emit_output {
            let p = &self.console.printer;
            self.console.line(&format!(
                "{} Account-{target_account} ({target_email})",
                p.accent("Activated")
            ));
            self.console.line("");
            self.print_switch_followup();
            self.console.line("");
        }
        let target_org = record_of(data, target_account)
            .map(|r| str_field(r, "organizationUuid").to_owned())
            .unwrap_or_default();
        self.replan_new_active(target_account, &target_email, &target_org);
        Ok(SwitchOp {
            from: from_ref,
            to: to_ref,
            warnings: warnings_out.clone(),
        })
    }

    /// The note after a successful switch, keyed to where the live
    /// credential write landed.
    ///
    /// A restart is never required: Claude Code drops its cached token when
    /// `.credentials.json` changes (file storage: the next message) or when
    /// its macOS Keychain cache (about 30 s) expires. With no write this run,
    /// the routing decides.
    pub fn print_switch_followup(&self) {
        let backend = self
            .store
            .last_active_backend()
            .unwrap_or(if self.use_keychain() {
                ActiveBackend::Keychain
            } else {
                ActiveBackend::File
            });
        let p = &self.console.printer;
        let note = match backend {
            ActiveBackend::Keychain => {
                "Restart Claude Code to apply immediately — otherwise the session can take up to \
                 ~30 seconds to pick up the new account."
            }
            ActiveBackend::File => {
                "New account is active on your next message — no restart needed."
            }
        };
        self.console.line(&p.dimmed(note));
    }
}

/// What [`Switcher::switch_steps`] works from.
struct SwitchStep<'a> {
    current_account: &'a str,
    current_email: &'a str,
    target_account: &'a str,
    target_email: &'a str,
    original_creds: &'a str,
    original_config: &'a str,
    provenance: &'a Provenance,
    emit_output: bool,
}
