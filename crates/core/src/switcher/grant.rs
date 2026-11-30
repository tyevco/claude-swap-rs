//! The consume gate: the serialisation every backup refresh-token POST goes
//! through (`consume_backup_grant`), and the stash adoption that completes a
//! prior gate's failed persist (`_adopt_stashed_successor`).
//!
//! A refresh token is one-time-use: an accepted refresh retires it
//! server-side, so POSTing it twice yields `invalid_grant`, and losing the
//! successor loses the account's login. Hence three rules:
//!
//! - **One in-flight consume per slot.** A per-slot *consume lock*
//!   (`credentials/.consume-<num>.lock`) is held across re-read, POST and
//!   CAS. The account lock never covers the network call.
//! - **POST the freshest copy.** The slot's grant is re-read under the
//!   account lock (after adopting any stashed successor), never taken from
//!   the caller's snapshot, which may be a superseded generation.
//! - **A consumed generation is never dropped.** After the POST the
//!   successor is either persisted (when the slot still holds the generation
//!   that was POSTed) or stashed in the unclaimed store keyed by
//!   `consumedFp`, where the next pass adopts it. Nothing past the POST
//!   returns an error: callers run in the never-raises collect pass.

use std::cell::RefCell;

use serde_json::{Map, Value};

use super::format::fingerprint_head;
use super::roster::{record_of, str_field};
use super::{Fault, Switcher};
use crate::credentials::ManifestVerdict;
use crate::locking::{DEFAULT_TIMEOUT, FileLock};
use crate::oauth::{self, RefreshOutcome};
use crate::session::{is_session_stale, read_session_credentials, session_identity_drifted};
use crate::{Error, Result};

/// Stash reasons that leave the slot on the generation whose grant was just
/// spent: the outcome is demoted to `transient` so no caller activates it.
pub const DEMOTING_STASH_REASONS: &[&str] = &[
    "consume-gate-persist-failed",
    "consume-gate-persist-lock-failed",
    "consume-gate-unpersisted",
    "consume-gate-store-unreadable",
];

/// What the locked re-read decided.
enum PreConsume {
    /// The gate is done before any POST.
    Done(RefreshOutcome),
    /// POST `input`, whose fingerprint is `consumed_fp`.
    Post {
        input: String,
        oauth: Map<String, Value>,
        consumed_fp: Option<String>,
    },
}

/// Python's `(d or {}).get("expiresAt") or 0` for a comparison: a falsy
/// value is 0, a number is itself, and anything else is the `TypeError` the
/// comparison would raise.
fn expiry_for_compare(oauth: &Map<String, Value>) -> Result<f64> {
    match oauth.get("expiresAt") {
        None => Ok(0.0),
        Some(v) if !oauth::truthy(v) => Ok(0.0),
        Some(v) => oauth::number_like(Some(v))
            .ok_or_else(|| Error::InvalidValue("expiresAt is not a number".into())),
    }
}

impl Switcher {
    /// The gate through which a backup refresh token is consumed.
    ///
    /// Not the only site that POSTs one: `_fetch_active_usage`'s recovery
    /// branch can POST the slot's backup grant too, when the live bytes moved
    /// or were cleared. It takes this same per-slot consume lock, in the same
    /// order; what is single is the serialisation, not the call site.
    ///
    /// Adopt a stashed successor and re-read under the account lock, POST
    /// outside it, then CAS on the refresh-token fingerprint and either
    /// persist or stash. A grant the live login also holds is not POSTed
    /// (`live-login`): its successor would reach the backup only.
    ///
    /// `credentials` is the slot's now-current credential on success (ours,
    /// or a racing writer's adopted newer lineage); `error` carries the
    /// refresh failure unchanged, or one of the gate's own kinds
    /// (`store-unmirrored`, `consume-busy`, `stash-unreadable`, `live-login`,
    /// `transient`). Every outcome past the re-read carries `consumed_fp`:
    /// strike binding must follow the bytes the gate POSTed, which may differ
    /// from the caller's snapshot.
    ///
    /// The caller must NOT hold the account lock (it is not reentrant).
    pub fn consume_backup_grant(
        &self,
        account_num: &str,
        email: &str,
        snapshot: &str,
    ) -> RefreshOutcome {
        // Claude Code ≥2.1.220 honours CLAUDE_SECURESTORAGE_CONFIG_DIR for its
        // credential store. cswap mirrors that on the capture path
        // (`read_capture_credentials`), but the consume and switch paths
        // resolve the default store: consuming a grant read there while
        // Claude Code reads and writes the redirected one is the stale-copy
        // failure by construction. Its own kind, because it is deterministic
        // and self-inflicted: a transient would fall through to a
        // guaranteed-401 usage call every pass and read as network trouble.
        if self
            .env
            .var_nonempty("CLAUDE_SECURESTORAGE_CONFIG_DIR")
            .is_some()
        {
            log::warn!(
                "CLAUDE_SECURESTORAGE_CONFIG_DIR is set; cswap mirrors it when capturing a \
                 credential but not when consuming one, so refusing to consume account \
                 {account_num}'s refresh token (unset the variable or run from a normal shell)."
            );
            return RefreshOutcome::failed("store-unmirrored");
        }

        // One in-flight consume per slot, held across re-read, POST and CAS.
        // The account lock cannot cover the POST (no network under a lock
        // others contend on), which left a window where a second gate
        // re-read the unchanged backup and POSTed the same grant. This lock
        // is contended only by other gates, and the POST is bounded (10 s),
        // so a loser waits briefly or defers.
        let consume_lock = if self.fault(Fault::ConsumeLock { account_num }).is_err() {
            Ok(None)
        } else {
            FileLock::acquire(
                &self.env,
                &self
                    .credentials_dir
                    .join(format!(".consume-{account_num}.lock")),
                DEFAULT_TIMEOUT,
            )
        };
        match consume_lock {
            Ok(Some(_lock)) => self.consume_backup_grant_locked(account_num, email, snapshot),
            Ok(None) => {
                log::info!(
                    "Another consume is in flight for account {account_num}; deferring to the \
                     next pass."
                );
                // Nothing failed and nothing is remote: another gate holds the
                // slot and will finish. Its own kind, so the tick does not
                // blame the network for serialisation working as designed.
                RefreshOutcome::failed("consume-busy")
            }
            Err(e) => {
                log::warn!("Could not open account {account_num}'s consume lock; deferring. ({e})");
                RefreshOutcome::failed("transient")
            }
        }
    }

    /// The locked re-read: adopt a stash, re-read, apply session-profile
    /// precedence. Every write here happens before the POST.
    fn pre_consume(&self, account_num: &str, email: &str) -> Result<PreConsume> {
        let _lock = self.account_lock()?;
        let (mut current, unreadable) = self.read_account_credentials_ex(account_num, email, false);
        if unreadable {
            // The backup may exist but cannot be seen (Keychain locked or
            // denied): the snapshot is exactly the possibly-superseded copy
            // this gate exists to never consume.
            log::info!(
                "Backup for account {account_num} unreadable (keychain); deferring the refresh."
            );
            return Ok(PreConsume::Done(RefreshOutcome::failed("transient")));
        }
        // A stashed successor from a prior gate whose persist failed: if the
        // store still holds the generation it superseded, writing it back IS
        // the pending persist, and saves consuming a grant at all.
        match self.adopt_stashed_successor(account_num, email, &current) {
            Ok(Some(adopted)) => current = adopted,
            Ok(None) => {}
            Err(Error::CredentialRead(why)) => {
                // The slot's only successor is unreadable. Deferring is right:
                // the bytes are the sole copy of a generation this slot already
                // consumed, and nothing on disk tells "locked for a minute"
                // from "locked forever". What must not stay is the label
                // `transient`, which the tick renders as network trouble, on a
                // condition only the operator can clear (unlock the Keychain,
                // fix the mode, remount) or drop (`cswap unclaimed --purge`).
                log::info!(
                    "Account {account_num}'s stashed successor is unreadable; deferring the \
                     refresh. ({why})"
                );
                return Ok(PreConsume::Done(RefreshOutcome::failed("stash-unreadable")));
            }
            Err(e) => return Err(e),
        }
        if current.is_empty() {
            // ABSENT, not unreadable: the slot was removed between the
            // caller's read and this one. Falling back to the snapshot would
            // spend a grant for a deleted account and stash a successor keyed
            // to a generation no slot holds, which nothing can adopt. The CAS
            // below refuses to WRITE such a successor
            // (`consume-gate-slot-removed`); this is the same rule before the
            // grant is spent. Every production caller reads its snapshot from
            // the backup store, so absent here really does mean gone.
            log::info!(
                "Account {account_num}'s stored credential is gone; deferring the refresh \
                 rather than consuming a grant for a slot that no longer exists."
            );
            return Ok(PreConsume::Done(RefreshOutcome::failed("transient")));
        }
        let mut input = current;
        let mut input_oauth = oauth::extract_oauth_data(&input);
        // Session-profile precedence: only when nothing runs against the
        // profile (a live Claude Code rotates its own tokens) and the
        // profile's identity, org included, still matches the slot.
        let data = self.get_sequence_data()?.unwrap_or_default();
        let org_uuid = record_of(&data, account_num)
            .map(|r| str_field(r, "organizationUuid").to_owned())
            .unwrap_or_default();
        let sdir = self.session_dir(account_num, email);
        if self.live_session_pids(account_num, email).is_empty()
            && let Some(profile) =
                read_session_credentials(&self.env, &sdir).filter(|p| !p.is_empty())
            // A stale-marked profile is presumed stale against the backup (it
            // changed under a live session, e.g. a deliberate re-add), so it
            // never supersedes it.
            && !is_session_stale(&sdir)
            && !session_identity_drifted(&sdir, email, &org_uuid)
            && let Some(prof_oauth) = oauth::extract_oauth_data(&profile)
            && prof_oauth.get("accessToken").is_some_and(oauth::truthy)
            && prof_oauth.get("refreshToken").is_some_and(oauth::truthy)
            && oauth::credential_fingerprint(&profile) != oauth::credential_fingerprint(&input)
            && expiry_for_compare(&prof_oauth)?
                > expiry_for_compare(input_oauth.as_ref().unwrap_or(&Map::new()))?
        {
            // The profile holds the newer generation, so the backup's grant
            // is already consumed. Resync the slot to the live lineage, then
            // consume THAT.
            self.write_account_credentials(account_num, email, &profile)?;
            input = profile;
            input_oauth = Some(prof_oauth);
        }
        let consumed_fp = oauth::credential_fingerprint(&input);
        Ok(PreConsume::Post {
            input,
            oauth: input_oauth.unwrap_or_default(),
            consumed_fp,
        })
    }

    /// The body of [`Switcher::consume_backup_grant`]; the caller holds the
    /// slot's consume lock.
    fn consume_backup_grant_locked(
        &self,
        account_num: &str,
        email: &str,
        snapshot: &str,
    ) -> RefreshOutcome {
        let (input, input_oauth, consumed_fp) = match self.pre_consume(account_num, email) {
            Ok(PreConsume::Done(outcome)) => return outcome,
            Ok(PreConsume::Post {
                input,
                oauth,
                consumed_fp,
            }) => (input, oauth, consumed_fp),
            Err(Error::Lock(_)) => {
                // Nothing consumed yet: a holder (switch, collector, Claude
                // Code) owns the slot. Defer rather than fail callers that
                // promise never to.
                log::info!(
                    "Slot lock held elsewhere; deferring account {account_num}'s backup refresh \
                     to the next pass."
                );
                return RefreshOutcome::failed("transient");
            }
            Err(e) => {
                // No POST has been issued, so no grant of ours is outstanding.
                // "Nothing consumed" is about the POST, not the store: the
                // adoption and the resync write before this point, and the
                // strict `sequence.json` read comes after the adoption, so a
                // torn roster lands here over a slot already freshened.
                // `transient` is still right: deferring costs a pass and
                // spends nothing.
                log::warn!("Pre-consume window failed for account {account_num}; deferring. ({e})");
                return RefreshOutcome::failed("transient");
            }
        };

        let snap_at = oauth::extract_oauth_data(snapshot)
            .and_then(|d| d.get("accessToken").cloned())
            .filter(oauth::truthy);
        let input_at = input_oauth.get("accessToken").filter(|v| oauth::truthy(v));
        if let (Some(input_at), Some(snap_at)) = (input_at, &snap_at)
            && input_at != snap_at
            && !oauth::is_oauth_token_expired(input_oauth.get("expiresAt"), self.env.clock.now())
        {
            // The world already moved past the caller's snapshot AND the
            // current generation is fresh: the refresh the caller wanted has
            // happened (a racing gate's rotation, an adopted stash, a live
            // profile's newer family). Consuming another grant would burn a
            // generation for nothing. When the re-read equals the snapshot
            // (the 401-retry shape) this never fires and the POST proceeds.
            return RefreshOutcome {
                credentials: Some(input),
                consumed_fp,
                ..Default::default()
            };
        }

        match self.live_login_holds(&input) {
            None => {
                // Whether the live login holds this grant cannot be told:
                // defer, nothing consumed.
                log::info!(
                    "Live credential unreadable; deferring account {account_num}'s backup \
                     refresh to the next pass."
                );
                return RefreshOutcome::failed("transient");
            }
            Some(true) => {
                // A grant the live login also holds is Claude Code's to renew.
                // The successor would reach the backup only, leaving the live
                // store on a spent refresh token. A slot arrives here as
                // inactive with the live grant when `~/.claude.json` names
                // another account than the live credential's, or a switch
                // activated it after this pass decided it was inactive. Its
                // own kind: a caller that carries on with the stored
                // credential after a failed refresh (`cswap run` seeding a
                // profile) would hand a second Claude Code the same grant.
                log::info!(
                    "Account {account_num}'s stored login is the live login; leaving its \
                     renewal to Claude Code."
                );
                return RefreshOutcome {
                    error: Some("live-login".into()),
                    consumed_fp,
                    ..Default::default()
                };
            }
            Some(false) => {}
        }

        // Every POST is bracketed in the log: this line, then one for how it
        // ended (saved, stashed, or no successor). A start with nothing after
        // it means the process stopped in between, the one case where the
        // grant may be spent with nothing to show for it.
        log::info!(
            "Refresh starting for account {account_num} ({}).",
            fingerprint_head(consumed_fp.as_deref())
        );
        let result = self.post_refresh(&input);
        let successor = match (&result.error, &result.credentials) {
            (None, Some(c)) if !c.is_empty() => c.clone(),
            _ => {
                log::info!(
                    "Refresh for account {account_num} ended without a successor ({}).",
                    result.error.as_deref().unwrap_or("empty reply")
                );
                return RefreshOutcome {
                    consumed_fp,
                    ..result
                };
            }
        };

        let stashed_reason: RefCell<&'static str> = RefCell::new("");
        // A consumed generation is never discarded: park the successor where
        // the next pass adopts it. `consumedFp` is the adoption key, the
        // generation this successor superseded. The reason is recorded only
        // once the write succeeded.
        let stash_successor = |reason: &'static str, note: &str| -> Result<()> {
            let mut context = Map::new();
            context.insert("reason".into(), reason.into());
            context.insert("configSlot".into(), account_num.into());
            context.insert(
                "consumedFp".into(),
                consumed_fp.clone().map_or(Value::Null, Value::String),
            );
            context.insert(
                "fingerprint".into(),
                oauth::credential_fingerprint(&successor).map_or(Value::Null, Value::String),
            );
            self.write_unclaimed_credential(&successor, context)?;
            *stashed_reason.borrow_mut() = reason;
            log::warn!("{note}");
            Ok(())
        };

        let mut outcome_creds = successor.clone();
        let persisted: Result<()> = (|| {
            let _lock = match self.account_lock() {
                Ok(lock) => lock,
                Err(Error::Lock(_)) => {
                    // The grant IS consumed: the successor must survive even
                    // though the persist lock is unavailable.
                    return stash_successor(
                        "consume-gate-persist-lock-failed",
                        &format!(
                            "Slot lock unavailable after consuming account {account_num}'s \
                             grant; successor stashed for the next pass."
                        ),
                    );
                }
                Err(e) => return Err(e),
            };
            let (store_now, store_unreadable) =
                self.read_account_credentials_ex(account_num, email, false);
            if store_unreadable {
                // The Keychain locked during the POST. The CAS cannot be
                // evaluated (a write could clobber a racing writer), and the
                // grant IS spent with the slot possibly still on the
                // generation that spent it: stash AND demote.
                stash_successor(
                    "consume-gate-store-unreadable",
                    &format!(
                        "Account {account_num}'s stored credential was unreadable (keychain) \
                         after a refresh POST; successor stashed, nothing rewritten."
                    ),
                )
            } else if store_now.is_empty() {
                // Emptied mid-POST (remove-account): writing the successor
                // back would resurrect credentials the user just deleted.
                stash_successor(
                    "consume-gate-slot-removed",
                    &format!(
                        "Account {account_num}'s stored credential disappeared during a \
                         refresh POST; successor stashed, nothing rewritten."
                    ),
                )
            } else if oauth::credential_fingerprint(&store_now) != consumed_fp {
                // A writer replaced the lineage while the POST was in flight:
                // stash ours, adopt the store's newer credential.
                stash_successor(
                    "consume-gate-cas-conflict",
                    &format!(
                        "Backup lineage for account {account_num} moved during a refresh POST; \
                         successor stashed, adopting the newer store credential."
                    ),
                )?;
                outcome_creds = store_now;
                Ok(())
            } else {
                self.write_account_credentials(account_num, email, &successor)?;
                log::info!(
                    "Refresh for account {account_num} saved its successor ({}).",
                    fingerprint_head(oauth::credential_fingerprint(&successor).as_deref())
                );
                Ok(())
            }
        })();
        if let Err(e) = persisted {
            // The grant IS consumed and callers promise never to fail: a
            // persist OR stash failure must not escape. The last resort is
            // the stash; if that fails too, the successor survives only in
            // this outcome, so say so loudly.
            log::warn!(
                "Persisting account {account_num}'s refreshed credential failed; stashing \
                 instead. ({e})"
            );
            if let Err(e) = stash_successor(
                "consume-gate-persist-failed",
                &format!(
                    "Persist failed after consuming account {account_num}'s grant; successor \
                     stashed for the next pass."
                ),
            ) {
                *stashed_reason.borrow_mut() = "consume-gate-unpersisted";
                log::error!(
                    "Account {account_num}'s consumed successor could not be persisted or \
                     stashed — it survives only for this pass. Fix the storage failure, then \
                     `cswap login {account_num}` if the slot strikes. ({e})"
                );
            }
        }
        let stashed_reason = *stashed_reason.borrow();
        if DEMOTING_STASH_REASONS.contains(&stashed_reason) {
            // Parked, not persisted: the slot still holds the generation
            // whose grant was just spent. Callers read `error == None` as
            // "freshened and safe to activate"; activating it would install
            // an expired access token that can never refresh. Report
            // transient so the caller defers; the next pass adopts the stash.
            // The credentials still ride along for a caller that only needs a
            // live token for this request.
            //
            // Two reasons are excluded. A REMOVED slot has nothing to
            // activate or retry, so deferring would turn a completed user
            // action into a recurring error. A CAS CONFLICT leaves the slot
            // freshened by the racing writer, whose lineage was adopted:
            // reporting it as an error made `_freshen_target` skip a healthy
            // candidate on every multi-surface race.
            return RefreshOutcome {
                credentials: Some(outcome_creds),
                error: Some("transient".into()),
                token_account: result.token_account,
                consumed_fp,
                // `consume-gate-unpersisted` is the one demoting reason that
                // parked nothing.
                stashed: stashed_reason != "consume-gate-unpersisted",
            };
        }
        RefreshOutcome {
            credentials: Some(outcome_creds),
            error: None,
            token_account: result.token_account,
            consumed_fp,
            stashed: false,
        }
    }

    /// Whether the live store holds the refresh token in `credentials`.
    ///
    /// `Some(true)` on an exact match. `Some(false)` when `credentials` carry
    /// no refresh token, or the live store was read and holds another
    /// credential or none. `None` when the live store could not be read for
    /// certain: a read error, an unreadable Keychain, or a Keychain failure a
    /// fallback file covered, whose bytes may be an older generation than the
    /// one Claude Code holds.
    pub fn live_login_holds(&self, credentials: &str) -> Option<bool> {
        let has_rt = oauth::extract_oauth_data(credentials)
            .is_some_and(|d| d.get("refreshToken").is_some_and(oauth::truthy));
        if !has_rt {
            return Some(false);
        }
        let live = self.read_active_credentials();
        if live.keychain_unavailable || live.degraded {
            return None;
        }
        let value = live.value?;
        Some(
            !value.is_empty()
                && oauth::credential_fingerprint(&value)
                    == oauth::credential_fingerprint(credentials),
        )
    }

    /// Drop one stash entry as housekeeping. Never fails.
    ///
    /// Every call is inside the adoption scan, and the one that matters runs
    /// AFTER the slot was advanced. The manifest rewrite can fail (a full
    /// disk, a read-only mount, a lock timeout), and an error escaping a
    /// COMPLETED adoption is read by the gate as a failed refresh, so it
    /// would re-POST a generation this pass already consumed. Losing a retire
    /// costs one stale row, retried next pass or dropped by
    /// `cswap unclaimed --purge`; losing the adoption discards a live
    /// credential already in the store. So: log and continue.
    fn retire_stash_entry(&self, entry_id: &str, account_num: &str) {
        if let Err(e) = self.remove_unclaimed_credential(entry_id) {
            log::warn!(
                "Could not retire account {account_num}'s stash entry {entry_id}; leaving it \
                 for the next pass (`cswap unclaimed --purge` drops it by hand). ({e})"
            );
        }
    }

    /// Complete a prior gate's failed persist from the unclaimed stash.
    ///
    /// A stash entry records `consumedFp`, the generation its credential
    /// superseded. When the slot still stores exactly that generation, the
    /// stored refresh token is already consumed and the stash holds its live
    /// successor: write it back (the pending persist) and drop the entry.
    /// Returns the adopted credentials, or `None` when nothing applies.
    ///
    /// [`Error::CredentialRead`] when the rows cannot be established (the
    /// manifest is unreadable, or corrupt with entry files on disk) or the
    /// only row on this generation is unreadable: every such row may be the
    /// sole record of a consumed generation, and an empty scan would make
    /// the caller POST the slot's spent one. That POST returns
    /// `invalid_grant`, sets nothing aside, and quarantines a live account
    /// while its successor sits orphaned on disk.
    ///
    /// The caller holds the account lock.
    pub fn adopt_stashed_successor(
        &self,
        account_num: &str,
        email: &str,
        current: &str,
    ) -> Result<Option<String>> {
        let Some(cur_fp) = oauth::credential_fingerprint(current) else {
            return Ok(None);
        };
        // A row merely unreadable THIS instant must not stop the scan before
        // a readable sibling on the same generation is tried (repeated
        // persist failures can stash several against one consumedFp).
        let mut deferred_entry_id: Option<String> = None;
        let (manifest, verdict) = self.store.read_stash_manifest_ex();
        if verdict == ManifestVerdict::Unreadable
            || (verdict == ManifestVerdict::Corrupt && self.store.stash_entry_files_exist())
        {
            // CORRUPT with no entry files falls through instead: `{}` is then
            // provably "nothing pending", and proceeding lets the next
            // manifest write set the bad file aside, the only repair. The
            // fail-closed case keeps an exit: `cswap unclaimed` lists orphan
            // entry files by glob, and `--purge` drops them.
            let verdict = if verdict == ManifestVerdict::Unreadable {
                "unreadable"
            } else {
                "corrupt"
            };
            return Err(Error::CredentialRead(format!(
                "the unclaimed manifest is {verdict} and stashed entry files exist; deferring \
                 account {account_num}'s adoption rather than POSTing a generation a stashed \
                 successor may already have superseded (`cswap unclaimed` lists them, \
                 `--purge` drops one)"
            )));
        }
        for (entry_id, meta) in &manifest {
            let field = |k: &str| meta.get(k).and_then(Value::as_str);
            if field("configSlot") != Some(account_num) {
                continue;
            }
            if field("consumedFp") != Some(cur_fp.as_str()) {
                if field("reason") == Some("consume-gate-cas-conflict") {
                    // A CAS-conflict entry can never match: the conflict means
                    // the store moved off the generation we consumed, and the
                    // store only moves forward. Left alone these accumulate
                    // one file per conflict, the common outcome on a busy
                    // multi-surface setup. Retiring is safe: the gate adopted
                    // the newer lineage in the same breath, so this successor
                    // branches off a superseded generation.
                    self.retire_stash_entry(entry_id, account_num);
                    log::info!(
                        "Retired account {account_num}'s CAS-conflict stash entry: its \
                         generation was superseded by the writer that won the race, so no \
                         pass can ever adopt it."
                    );
                } else if self.store.read_unclaimed_credential(entry_id) == (String::new(), false) {
                    // No bytes (absent or corrupt) and no matching generation:
                    // nothing can ever adopt this row. It is the state a
                    // FAILED retire leaves (the bytes are unlinked before the
                    // manifest rewrite). The reader, not an existence check, so
                    // an EACCES/EIO cannot strand an adoptable sibling; a
                    // merely UNREADABLE row survives, since its bytes may hold
                    // a real superseded token (`--purge` is the operator's
                    // call).
                    self.retire_stash_entry(entry_id, account_num);
                    log::info!(
                        "Retired account {account_num}'s byte-less stash entry: its credential \
                         is gone and its generation has passed, so no pass could ever adopt it."
                    );
                }
                continue;
            }
            let (creds, unreadable) = self.store.read_unclaimed_credential(entry_id);
            if unreadable {
                // The SOLE copy of a generation a prior pass consumed and
                // could not persist. Falling through would POST the slot's
                // spent generation. Remember it and look for a readable
                // sibling first.
                deferred_entry_id.get_or_insert_with(|| entry_id.clone());
                continue;
            }
            if creds.is_empty() {
                // Absent or corrupt: the bytes are permanently gone, so
                // nothing can adopt this row. Retire it now, or it is
                // rescanned every pass and leaks into `--json`'s
                // unclaimedCredentials forever.
                self.retire_stash_entry(entry_id, account_num);
                log::info!(
                    "Retired account {account_num}'s unreadable-bytes stash entry: its \
                     generation is gone, so no pass could ever adopt it."
                );
                continue;
            }
            // The wrapper, which cannot fail past its own store write (a
            // failed session invalidation leaves the stale marker instead).
            self.write_account_credentials(account_num, email, &creds)?;
            // Housekeeping, and never fatal: the slot is advanced.
            self.retire_stash_entry(entry_id, account_num);
            log::info!(
                "Adopted account {account_num}'s stashed successor ({}): the stored generation \
                 was already consumed by the gate pass that stashed it.",
                field("reason").unwrap_or("unknown")
            );
            return Ok(Some(creds));
        }
        if let Some(entry_id) = deferred_entry_id {
            // No row on this generation adopted, and the deferred one is the
            // only copy of a generation this slot already consumed.
            return Err(Error::CredentialRead(format!(
                "stash entry {entry_id} for account {account_num} is unreadable; deferring \
                 adoption rather than discarding its generation"
            )));
        }
        Ok(None)
    }
}
