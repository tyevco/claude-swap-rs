//! The usage collector: one pass reads every managed account's metadata and
//! credential, quarantines dead lineages, reserves the accounts due a fetch,
//! fetches them in parallel (no lock held, except the active account's locked
//! refresh in [`super::refresh`]), and records the outcomes with their next
//! poll plans. Ports `_build_accounts_info`, `_static_usage_sentinel`,
//! `_fetch_account_usage`, `_read_only_fetch`, `_run_usage_fetches`,
//! `_collect_usage_entries`, `_active_login_replaced`, `_save_active_login`,
//! `_slot_token_dead`, `_entry_token_dead`, `_plans_after_fetch`,
//! `_replan_new_active` and `_usage_by_account`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::refresh::{full_pair, has};
use super::roster::{accounts_of, sequence_of, str_field};
use super::{AccountInfoRow, Switcher, UsageCall};
use crate::credentials::looks_like_api_key;
use crate::json_output::{
    USAGE_API_KEY, USAGE_KEYCHAIN_UNAVAILABLE, USAGE_NO_CREDENTIALS, USAGE_RELOGIN_REQUIRED,
    USAGE_TOKEN_EXPIRED,
};
use crate::oauth::{self, credential_fingerprint, extract_oauth_data};
use crate::poll_policy::{self, PlanInput};
use crate::session::{read_session_credentials, session_identity_drifted};
use crate::usage_store::{Decision, FetchRecord, Identities, PollPlan, UsageEntry, with_sentinel};
use crate::{Error, Result};

impl Switcher {
    /// Every managed account as `(num, email, org_name, org_uuid, is_active,
    /// creds, alias)`, in `sequence` order.
    ///
    /// Shared by `list` and the usage-aware switch helpers, so the active
    /// slot is detected and credentials are read in exactly one place. The
    /// active account's credential comes from Claude Code's live store (and
    /// this thread's active-read verdict is recorded from that read); every
    /// other slot reads its backup through the display read cache. Nothing
    /// writes or POSTs that cached value: the consume gate re-reads under its
    /// lock, and strike healing re-reads before it clears
    /// ([`Switcher::entry_token_dead`]).
    pub fn build_accounts_info(&self) -> Result<Vec<AccountInfoRow>> {
        let data = self.get_sequence_data_migrated()?.unwrap_or_default();
        let active_num = self
            .get_current_account()
            .and_then(|(email, org)| Self::find_account_slot(&data, &email, &org));
        // Reset each build; set below only from the active slot's read.
        self.record_active_verdict(None);
        let empty = serde_json::Map::new();
        let mut rows = Vec::new();
        for num in sequence_of(&data) {
            let account = accounts_of(&data)
                .and_then(|a| a.get(&num))
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let email = account
                .get("email")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let is_active = active_num.as_deref() == Some(num.as_str());
            let credentials = if is_active {
                let active = self.read_active_credentials();
                let value = active.value.clone().unwrap_or_default();
                self.record_active_verdict(Some(active));
                value
            } else {
                self.read_account_credentials_with(&num, &email, true)
            };
            rows.push(AccountInfoRow {
                number: num.parse().unwrap_or_default(),
                org_name: str_field(account, "organizationName").to_owned(),
                org_uuid: str_field(account, "organizationUuid").to_owned(),
                alias: str_field(account, "alias").to_owned(),
                email,
                is_active,
                credentials,
            });
        }
        Ok(rows)
    }

    /// A sentinel state derivable without any network call, or `None`.
    /// Re-derived every pass (never persisted), so it cannot outlive its
    /// cause.
    ///
    /// An expired active token is not a static state: the fetch path
    /// refreshes it under Claude Code's lock protocol, so the pass must reach
    /// it. "token expired" surfaces only from the fetch path itself.
    pub fn static_usage_sentinel(&self, row: &AccountInfoRow) -> Option<&'static str> {
        let creds = row.credentials.as_str();
        if looks_like_api_key(Some(creds)) {
            return Some(USAGE_API_KEY);
        }
        if !creds.is_empty() && oauth::extract_access_token(creds).is_some() {
            return None;
        }
        if row.is_active && (self.active_keychain_unavailable() || self.active_read_unreadable()) {
            return Some(USAGE_KEYCHAIN_UNAVAILABLE);
        }
        // THIS slot's own read verdict (from the display cache: a hit is the
        // read just made, and after a failure the cooldown makes this free of
        // spawns), not a process flag one slot's clean read erases for all.
        // "no credentials" would send the user to re-add a slot that has one.
        if !row.is_active
            && self
                .read_account_credentials_ex(&row.number.to_string(), &row.email, true)
                .1
        {
            return Some(USAGE_KEYCHAIN_UNAVAILABLE);
        }
        Some(USAGE_NO_CREDENTIALS)
    }

    /// One network fetch for one account. Never fails. `rejected_fp` is the
    /// row's refused-credential stamp, `last_usage` its stored reading.
    pub fn fetch_account_usage(
        &self,
        row: &AccountInfoRow,
        rejected_fp: Option<&str>,
        last_usage: Option<&Value>,
    ) -> FetchRecord {
        let num = row.number.to_string();
        let (email, org_uuid) = (row.email.as_str(), row.org_uuid.as_str());
        // The active account owns the live credential: the locked-refresh
        // path, owner or not.
        if row.is_active {
            return self.fetch_active_usage(&num, email, &row.credentials, org_uuid, last_usage);
        }
        let mut creds = row.credentials.clone();
        let mut has_live_session = !self.live_session_pids(&num, email).is_empty();

        // A session profile supersedes the backup as this account's
        // credential truth: claude rotates the family inside the profile and
        // the backup catches up only once the session exits, so while one is
        // live the backup's refresh token is a consumed generation. Fetch with
        // the profile's newest credential, strictly read-only.
        let session_dir = self.session_dir(&num, email);
        let mut session_creds = read_session_credentials(&self.env, &session_dir);
        if session_creds.is_some() && session_identity_drifted(&session_dir, email, org_uuid) {
            // An in-session /login re-pointed the profile at another account;
            // its usage would be recorded under this slot's label. The backup
            // is both the right identity and safe to refresh.
            log::debug!(
                "Session profile for account {num} is logged in as a different account; \
                 fetching usage from the backup credential"
            );
            session_creds = None;
            has_live_session = false;
        }
        if session_creds.is_some() && !has_live_session {
            // The session exited: adopt the profile head into the backup and
            // take the idle path below, refresh included. An adoption that
            // could not be decided (an unreadable session record, lock
            // contention, an unreadable profile identity, a failed write)
            // keeps the profile's credential for the read-only fetch: the
            // backup path would POST a grant the profile may have consumed.
            let adopted = match self.adopt_session_credential(&num, email, org_uuid) {
                Ok(a) => a,
                Err(Error::Lock(_)) => None,
                Err(e) => {
                    log::warn!(
                        "Could not adopt account {num}'s session profile credential into its \
                         backup: {e}"
                    );
                    None
                }
            };
            if adopted == Some(true) {
                creds = session_creds.clone().unwrap_or_default();
            }
            if adopted.is_some() {
                session_creds = None;
            }
        }
        let now = self.env.clock.now();
        if let Some(session) = &session_creds
            && let Some(o) = extract_oauth_data(session).filter(|o| has(o, "accessToken"))
        {
            // The live claude refreshes lazily on its next call; a request
            // now would only 401.
            if oauth::is_oauth_token_expired(o.get("expiresAt"), now) {
                return FetchRecord::sentinel(USAGE_TOKEN_EXPIRED);
            }
            return self.read_only_fetch(&num, email, session, rejected_fp, last_usage);
        }

        if has_live_session || self.is_default_login_from_another_profile(email, org_uuid) {
            // No profile credential to read: the backup serves read-only, and
            // once the live claude rotated past it the server refuses it for
            // good. The default login polled from another profile's shell is
            // owned the same way: the default profile's claude still rotates
            // its family in the default store, and refreshing the backup would
            // log that claude out.
            let expires = extract_oauth_data(&creds).and_then(|o| o.get("expiresAt").cloned());
            if oauth::is_oauth_token_expired(expires.as_ref(), now) {
                return FetchRecord::sentinel(USAGE_TOKEN_EXPIRED);
            }
            return self.read_only_fetch(&num, email, &creds, rejected_fp, last_usage);
        }

        let call = UsageCall {
            account_num: &num,
            email,
            credentials: &creds,
            is_active: false,
            last_usage,
            via_gate: true,
        };
        let outcome = self.try_fetch_usage(&call);
        FetchRecord {
            usage: outcome.usage,
            error: outcome.error,
            retry_after_s: outcome.retry_after_s,
            struck_fp: outcome.struck_fp,
            ..Default::default()
        }
    }

    /// A fetch with a live session's credential, which cswap must never
    /// refresh. A 401 is the live claude having rotated past our copy, and it
    /// renews on its own next call, so the slot is expired rather than
    /// failing; the refused token is stamped on the row so no pass asks again
    /// until the credential changed. Every other error keeps its identity (a
    /// 429 above all: that budget is the account's).
    pub fn read_only_fetch(
        &self,
        num: &str,
        email: &str,
        creds: &str,
        rejected_fp: Option<&str>,
        last_usage: Option<&Value>,
    ) -> FetchRecord {
        let stamp = oauth::access_token_fingerprint(creds);
        if stamp.is_some() && stamp.as_deref() == rejected_fp {
            return FetchRecord::sentinel(USAGE_TOKEN_EXPIRED);
        }
        let call = UsageCall {
            account_num: num,
            email,
            credentials: creds,
            is_active: true,
            last_usage,
            via_gate: false,
        };
        let outcome = self.try_fetch_usage(&call);
        if outcome.error.as_deref() == Some("http-401") {
            return FetchRecord {
                sentinel: Some(USAGE_TOKEN_EXPIRED.into()),
                rejected_fp: stamp,
                ..Default::default()
            };
        }
        FetchRecord {
            usage: outcome.usage,
            error: outcome.error,
            retry_after_s: outcome.retry_after_s,
            ..Default::default()
        }
    }

    /// Fetch `infos` in parallel, staggering request starts so N accounts
    /// never hit the endpoint in the same instant. `entries` is the
    /// pre-fetch snapshot (each row's refused-credential stamp and stored
    /// reading). A slot in `relogged` (slot -> this collector's lease on its
    /// row) is fetched only once its new login is saved as its backup
    /// ([`Switcher::save_active_login`]). Every worker inherits this
    /// thread's active-read verdict.
    pub fn run_usage_fetches(
        &self,
        infos: &[&AccountInfoRow],
        entries: &BTreeMap<String, UsageEntry>,
        relogged: &BTreeMap<String, String>,
    ) -> BTreeMap<String, FetchRecord> {
        let stagger = self.fetch_stagger;
        let fetch_one = self.with_active_verdict(|(idx, row): (usize, &AccountInfoRow)| {
            if idx > 0 && !stagger.is_zero() {
                std::thread::sleep(stagger * idx as u32);
            }
            let num = row.number.to_string();
            let entry = entries.get(&num);
            if let Some(claim) = relogged.get(&num)
                && !self.save_active_login(row, claim)
            {
                // An error, not a sentinel: the store's failure backoff then
                // paces the next attempt.
                log::info!(
                    "Account {num}'s new login was not taken up this pass (ownership \
                     unverified, a store busy, or the row taken over by another collector); \
                     the next attempt waits for the backoff."
                );
                return (num, FetchRecord::failure("login-unverified", None));
            }
            let record = self.fetch_account_usage(
                row,
                entry.and_then(|e| e.rejected_fingerprint.as_deref()),
                entry.and_then(|e| e.last_good.as_ref()),
            );
            (num, record)
        });
        let fetch_one = &fetch_one;
        std::thread::scope(|scope| {
            let handles: Vec<_> = infos
                .iter()
                .enumerate()
                .map(|(idx, row)| scope.spawn(move || fetch_one((idx, row))))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                .collect()
        })
    }

    /// Store-backed usage collection: one [`UsageEntry`] per account.
    ///
    /// `fetch = None` (on-demand callers: list, status, the switch
    /// strategies, dashboards) makes every account a candidate but respects
    /// the persisted poll plans; the auto engine passes an explicit set whose
    /// members may beat the serve TTL when their plan says so or, unless
    /// `scheduled`, when escalation needs them fresh. Final eligibility
    /// (freshness, backoff, claims, plans) is decided atomically by
    /// [`crate::usage_store::UsageStore::reserve`], so concurrent collectors
    /// never double-fetch a slot. A successful fetch commits its adapted
    /// cadence with its measurement; a failed one only updates the error and
    /// backoff fields, so the last-good reading keeps being served.
    pub fn collect_usage_entries(
        &self,
        accounts_info: &[AccountInfoRow],
        fetch: Option<&BTreeSet<String>>,
        scheduled: bool,
    ) -> Result<BTreeMap<String, UsageEntry>> {
        let store = &self.usage_store;
        let identities: Identities = accounts_info
            .iter()
            .map(|r| (r.number.to_string(), (r.email.clone(), r.org_uuid.clone())))
            .collect();
        let info_by_num: BTreeMap<String, &AccountInfoRow> = accounts_info
            .iter()
            .map(|r| (r.number.to_string(), r))
            .collect();
        // Insertion (sequence) order, as Python's dict iterates.
        let order: Vec<String> = accounts_info.iter().map(|r| r.number.to_string()).collect();
        // Scoped-window models, so the 429-stale trust bound honours per-model
        // resets like the poll planner does.
        let models = self.poll_policy_inputs().models;
        let mut sentinels: BTreeMap<String, String> = BTreeMap::new();
        for num in &order {
            if let Some(s) = self.static_usage_sentinel(info_by_num[num]) {
                sentinels.insert(num.clone(), s.into());
            }
        }

        let mut entries = store.entries(&identities, &models);
        // Dead refresh-token lineage: quarantine. The sentinel drives the
        // "re-login needed" display and keeps the slot out of the fetch loop
        // that would otherwise 401 forever. `relogged` holds the quarantined
        // active slots that get an attempt all the same, because a new login
        // is waiting to be saved for them.
        let mut relogged: Vec<String> = Vec::new();
        for num in &order {
            if sentinels.contains_key(num) {
                continue;
            }
            let row = info_by_num[num];
            let entry = &entries[num];
            if self.entry_token_dead(entry, num, &row.email, &row.credentials, row.is_active) {
                if self.active_login_replaced(entry, row) {
                    relogged.push(num.clone());
                } else {
                    sentinels.insert(num.clone(), USAGE_RELOGIN_REQUIRED.into());
                }
            } else if entry.auth_dead_strikes > 0 && entry.token_dead(None) {
                // Struck, but no stored source still matches the condemned
                // generation: the fingerprint healed the verdict. Clear the
                // strike ROW too, or display and fetch eligibility disagree
                // and the slot freezes at last-good. A row under another
                // collector's lease is left to it.
                let one: Identities = [(num.clone(), identities[num].clone())].into();
                store.clear_dead_token(&[num.as_str()], &one, Some(&BTreeMap::new()))?;
                entries = store.entries(&identities, &models);
            }
        }
        let requested: Vec<&str> = order
            .iter()
            .filter(|n| !sentinels.contains_key(*n) && fetch.is_none_or(|f| f.contains(*n)))
            .map(String::as_str)
            .collect();
        let claims = match fetch {
            // Repair reset-parked plans written by releases that stopped
            // polling exhausted accounts until their advertised reset; the
            // store recognises that shape under the lock that installs the
            // claim, so a concurrent valid replan is never bypassed.
            None => store.reserve(&requested, &identities, true, true, &relogged)?,
            Some(_) => store.reserve(&requested, &identities, false, scheduled, &relogged)?,
        };
        // An expired ACTIVE credential that cannot reach the fetch path this
        // tick (backoff, another collector's claim, a poll plan) must still
        // surface as expired, so the auto engine idle-holds instead of
        // counting the gap toward a spurious failover.
        let now = self.now();
        let clock = self.env.clock.now();
        for num in &order {
            let row = info_by_num[num];
            if sentinels.contains_key(num) || !row.is_active || claims.contains_key(num) {
                continue;
            }
            if entries[num].held(now) {
                // Held for another machine's reading: it stays
                // decision-trusted, so there is no gap to idle-hold over.
                continue;
            }
            if let Some(o) = extract_oauth_data(&row.credentials)
                && oauth::is_oauth_token_expired(o.get("expiresAt"), clock)
            {
                sentinels.insert(num.clone(), USAGE_TOKEN_EXPIRED.into());
            }
        }

        let mut accepted = BTreeSet::new();
        if !claims.is_empty() {
            let pre = entries.clone();
            let infos: Vec<&AccountInfoRow> = order
                .iter()
                .filter(|n| claims.contains_key(*n))
                .map(|n| info_by_num[n])
                .collect();
            let relogged_claims: BTreeMap<String, String> = relogged
                .iter()
                .filter_map(|n| claims.get(n).map(|c| (n.clone(), c.clone())))
                .collect();
            let records = self.run_usage_fetches(&infos, &pre, &relogged_claims);
            let plans = self.plans_after_fetch(&records, &pre, &info_by_num);
            accepted = store.record(&records, &identities, Some(&claims), Some(&plans))?;
            for num in &accepted {
                if let Some(s) = records.get(num).and_then(|r| r.sentinel.clone()) {
                    sentinels.insert(num.clone(), s);
                }
            }
            entries = store.entries(&identities, &models);
            // A fetch that just returned invalid_grant advanced the strike to
            // the threshold; surface "re-login needed" in THIS pass.
            for num in &accepted {
                let row = info_by_num[num];
                if self.entry_token_dead(
                    &entries[num],
                    num,
                    &row.email,
                    &row.credentials,
                    row.is_active,
                ) {
                    sentinels.insert(num.clone(), USAGE_RELOGIN_REQUIRED.into());
                }
            }
        }
        // A re-logged slot with no recorded attempt this pass (not due, in
        // backoff, another collector's lease) is still quarantined.
        for num in &relogged {
            if !accepted.contains(num) {
                sentinels.insert(num.clone(), USAGE_RELOGIN_REQUIRED.into());
            }
        }
        Ok(order
            .iter()
            .map(|num| {
                let entry = entries.remove(num).unwrap_or_default();
                (
                    num.clone(),
                    with_sentinel(entry, sentinels.get(num).map(String::as_str)),
                )
            })
            .collect())
    }

    /// Whether a quarantined active slot's live login is a usable credential
    /// of another generation than the struck one.
    ///
    /// Logging in again with Claude Code writes the live store only; the slot
    /// backup keeps the struck generation, so [`Switcher::entry_token_dead`]
    /// keeps holding and the fetch that would update the backup is the one
    /// the quarantine withholds. Such a slot is offered to `reserve` despite
    /// its strike, and the fetch that wins the claim saves the new login
    /// first ([`Switcher::save_active_login`]).
    ///
    /// False for an incomplete live credential, for one that is expired or
    /// carries no finite expiry (nothing to verify with), for a degraded read
    /// (its bytes may be a stale copy), and for a strike recorded without a
    /// fingerprint (indistinguishable from the live generation).
    pub fn active_login_replaced(&self, entry: &UsageEntry, row: &AccountInfoRow) -> bool {
        if !row.is_active || self.active_read_degraded() {
            return false;
        }
        let live = extract_oauth_data(&row.credentials);
        if !full_pair(live.as_ref()) {
            return false;
        }
        let Some(expires_at) = live.as_ref().and_then(|o| o.get("expiresAt")) else {
            return false;
        };
        // Python's isinstance(int | float) excludes bool and strings.
        if !expires_at.as_f64().is_some_and(f64::is_finite) {
            return false;
        }
        if oauth::is_oauth_token_expired(Some(expires_at), self.env.clock.now()) {
            return false;
        }
        !entry.token_dead(credential_fingerprint(&row.credentials).as_deref())
    }

    /// Save a quarantined active slot's new live login as its backup and
    /// lift the quarantine. True once the backup holds that login and the
    /// strike is cleared under `claim_id`, the caller's lease on the row.
    ///
    /// The write is [`Switcher::resync_rotated_backup`]'s: the profile
    /// endpoint must name this slot's account, and the live store is re-read
    /// under the locks. Nothing is sent to the token endpoint. The strike is
    /// cleared here, lease kept, so the fetch that follows records as any
    /// other. On false the caller does not fetch: either nothing changed,
    /// another writer replaced the backup meanwhile, or the lease is no
    /// longer this collector's.
    pub fn save_active_login(&self, row: &AccountInfoRow, claim_id: &str) -> bool {
        let slot = row.number.to_string();
        self.resync_rotated_backup(&slot, &row.email, &row.org_uuid, &row.credentials);
        let (backup, unreadable) = self.read_account_credentials_ex(&slot, &row.email, false);
        if unreadable
            || backup.is_empty()
            || credential_fingerprint(&backup) != credential_fingerprint(&row.credentials)
        {
            return false;
        }
        let ids: Identities = [(slot.clone(), (row.email.clone(), row.org_uuid.clone()))].into();
        let claims: BTreeMap<String, String> = [(slot.clone(), claim_id.to_owned())].into();
        self.usage_store
            .clear_dead_token(&[slot.as_str()], &ids, Some(&claims))
            .is_ok_and(|cleared| cleared.contains(&slot))
    }

    /// Is this slot quarantined as refresh-token-dead, right now?
    ///
    /// [`Switcher::entry_token_dead`]'s question for a caller with only a
    /// slot number (`cswap import`'s auto-heal, the sign-in's "kept"
    /// decision), and it must agree with the collectors: the ACTIVE slot has
    /// two stored sources and a strike may bind to either.
    ///
    /// The org uuid is part of the row identity, so it comes from the roster:
    /// an empty one would match no real account's row. A source that cannot
    /// be read (a backup, or the live store for the active slot) cannot be
    /// condemned: false.
    pub fn slot_token_dead(&self, num: &str, email: &str) -> Result<bool> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        let org = accounts_of(&data)
            .and_then(|a| a.get(num))
            .and_then(Value::as_object)
            .map(|r| str_field(r, "organizationUuid").to_owned())
            .unwrap_or_default();
        let ident: Identities = [(num.to_owned(), (email.to_owned(), org))].into();
        let Some(entry) = self.usage_store.entries::<&str>(&ident, &[]).remove(num) else {
            return Ok(false);
        };
        let is_active = self.current_account_number()?.as_deref() == Some(num);
        let (backup, unreadable) = self.read_account_credentials_ex(num, email, false);
        if unreadable {
            return Ok(false);
        }
        // The stored source as the collector reports it: the LIVE credential
        // for the active slot. `value` is tri-state (`""` absent, `None` a
        // read error); a read error must not condemn.
        let stored = if is_active {
            match self.read_active_credentials().value {
                None => return Ok(false),
                Some(v) => v,
            }
        } else {
            backup
        };
        Ok(self.entry_token_dead(&entry, num, email, &stored, is_active))
    }

    /// Fingerprint-bound dead verdict against EVERY stored source.
    ///
    /// For an idle slot `stored` is the backup, the only source a strike can
    /// bind to. The ACTIVE slot has two: `stored` is the live credential, but
    /// the active recovery branch legitimately POSTs (and binds the strike
    /// to) the slot BACKUP. The strike holds while ANY stored source still
    /// matches the struck generation.
    ///
    /// Holding needs no read beyond `stored`; HEALING always re-reads the
    /// backup fresh. `stored` may be a display-cached backup, and a stale
    /// fingerprint may only ever over-hold: a "healed" answer is spent on
    /// `clear_dead_token`, which also lifts the backoff, and a cached
    /// generation would heal a newer generation's strike every pass. An
    /// unreadable backup holds the strike: erasing it would un-quarantine a
    /// dead account for good. `is_active` stays for the callers.
    pub fn entry_token_dead(
        &self,
        entry: &UsageEntry,
        num: &str,
        email: &str,
        stored: &str,
        _is_active: bool,
    ) -> bool {
        if !entry.token_dead(None) {
            return false;
        }
        if entry.token_dead(credential_fingerprint(stored).as_deref()) {
            return true;
        }
        let (backup, unreadable) = self.read_account_credentials_ex(num, email, false);
        if unreadable {
            return true;
        }
        !backup.is_empty() && entry.token_dead(credential_fingerprint(&backup).as_deref())
    }

    /// The cadence updates of the successful fetches, committed atomically
    /// with their outcomes. Failures are paced by the store's backoff and
    /// keep their past-due plan for when it lifts.
    pub fn plans_after_fetch(
        &self,
        records: &BTreeMap<String, FetchRecord>,
        pre: &BTreeMap<String, UsageEntry>,
        info_by_num: &BTreeMap<String, &AccountInfoRow>,
    ) -> BTreeMap<String, PollPlan> {
        let now = self.now();
        let inputs = self.poll_policy_inputs();
        let mut plans = BTreeMap::new();
        for (num, rec) in records {
            if rec.sentinel.is_some() || rec.error.is_some() {
                continue;
            }
            let before = pre.get(num);
            let input = PlanInput {
                prev_interval_s: before.and_then(|b| b.poll_interval_s),
                prev_usage: before.and_then(|b| b.last_good.as_ref()),
                new_usage: rec.usage.as_ref(),
                is_active: info_by_num.get(num).is_some_and(|r| r.is_active),
                threshold: inputs.threshold,
                weekly_threshold: inputs.weekly_threshold,
                models: &inputs.models,
                recent_429: before.is_some_and(|b| b.recent_429(now)),
                now,
            };
            // Tests plan without jitter (the rng midpoint), as the Python
            // suite's autouse `_deterministic_poll_jitter` does, so cadence
            // tests are clock-exact; `poll_policy`'s tests cover the jitter.
            #[cfg(not(test))]
            let mut rng = poll_policy::random_unit;
            #[cfg(test)]
            let mut rng = || 0.5;
            let (next, interval) = poll_policy::plan_after_fetch(&input, &mut rng);
            plans.insert(num.clone(), (Some(next), Some(interval)));
        }
        plans
    }

    /// Pull a just-activated account's poll plan to the active floor.
    ///
    /// Its stored plan was computed while it was an idle candidate and may
    /// wait up to `CANDIDATE_MAX_INTERVAL_S`. The deadline anchors on the
    /// last measurement (an old one comes due at once; a never-measured
    /// account stays plan-less), and the next poll only ever moves earlier.
    /// Best-effort: the switch this rides on has already committed.
    pub fn replan_new_active(&self, number: &str, email: &str, org_uuid: &str) {
        let ids: Identities = [(number.to_owned(), (email.to_owned(), org_uuid.to_owned()))].into();
        let now = self.now();
        let Some(entry) = self.usage_store.entries::<&str>(&ids, &[]).remove(number) else {
            return;
        };
        let Some(fetched_at) = entry.fetched_at else {
            return;
        };
        let next_poll = now.max(fetched_at + poll_policy::MIN_INTERVAL_S);
        if entry.next_poll_at.is_some_and(|n| n <= next_poll) {
            return;
        }
        let plan: BTreeMap<String, PollPlan> = [(
            number.to_owned(),
            (Some(next_poll), Some(poll_policy::MIN_INTERVAL_S)),
        )]
        .into();
        if let Err(e) = self.usage_store.set_poll_plan(&plan, &ids) {
            log::warn!("Post-switch poll re-plan failed (switch itself succeeded): {e}");
        }
    }

    /// Account number to decision-grade usage: a usage object (last-good,
    /// trusted while at most `usage_store::STALE_OK_S` old), a sentinel
    /// string, or `None` (unknown).
    pub fn usage_by_account(&self) -> Result<BTreeMap<String, Option<Value>>> {
        let info = self.build_accounts_info()?;
        let entries = self.collect_usage_entries(&info, None, false)?;
        Ok(entries
            .into_iter()
            .map(|(num, entry)| (num, decision_to_value(entry.decision_value())))
            .collect())
    }
}

/// A decision as the value Python's `decision_value()` returns.
pub fn decision_to_value(d: Option<Decision<'_>>) -> Option<Value> {
    match d? {
        Decision::Sentinel(s) => Some(Value::String(s.to_owned())),
        Decision::Usage(u) => Some(u.clone()),
    }
}
