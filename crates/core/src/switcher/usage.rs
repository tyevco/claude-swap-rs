//! The switcher's usage and subscription-plan glue: snapshots for the
//! interactive views, the plan collector, and the settings poll planning and
//! the usage fetch read.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::roster::{accounts_of, str_field};
use super::{SettingsStamp, Switcher, not_yet_ported};
use crate::models::{AccountSnapshot, AccountsSnapshot};
use crate::oauth::FetchOptions;
use crate::settings::{
    UsageSettings, load_settings, load_usage_settings, parse_model_names, settings_stamp,
};
use crate::subscription::{self, PlanStore};
use crate::usage_store::{Identities, UsageEntry};
use crate::{Error, Result, oauth};

/// One managed account as `_build_accounts_info` reads it (Python's
/// `(num, email, org_name, org_uuid, is_active, creds, alias)` tuple).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountInfoRow {
    pub number: i64,
    pub email: String,
    pub org_name: String,
    pub org_uuid: String,
    pub is_active: bool,
    /// The slot's credential: the live one for the active slot, the backup
    /// otherwise; `""` when there is none.
    pub credentials: String,
    pub alias: String,
}

/// The switch lines and models poll planning keys on.
#[derive(Debug, Clone, PartialEq)]
pub struct PollInputs {
    pub threshold: f64,
    pub weekly_threshold: Option<f64>,
    pub models: Vec<String>,
}

impl Switcher {
    /// Every managed account's metadata, active-slot detection and
    /// credential, in one pass. **Not yet ported** (a later slice).
    pub fn build_accounts_info(&self) -> Result<Vec<AccountInfoRow>> {
        Err(not_yet_ported("_build_accounts_info"))
    }

    /// The usage collector: store-backed entries for `accounts_info`,
    /// fetching the stale ones `fetch` allows. **Not yet ported** (a later
    /// slice).
    pub fn collect_usage_entries(
        &self,
        _accounts_info: &[AccountInfoRow],
        _fetch: Option<&BTreeSet<String>>,
        _scheduled: bool,
    ) -> Result<BTreeMap<String, UsageEntry>> {
        Err(not_yet_ported("_collect_usage_entries"))
    }

    /// Account number to decision-grade usage: a usage object (last-good,
    /// trusted while at most `usage_store::STALE_OK_S` old), a sentinel
    /// string, or `None` (unknown). **Not yet ported** (`_usage_by_account`
    /// is a later slice).
    pub fn usage_by_account(&self) -> Result<BTreeMap<String, Option<Value>>> {
        Err(not_yet_ported("_usage_by_account"))
    }

    /// Store-backed usage entries (ages, errors, poll state) per account.
    ///
    /// `fetch` restricts which accounts *may* be fetched this pass (the auto
    /// engine's scheduler); `None` makes every stale account eligible.
    /// `scheduled` keeps valid future plans while still letting due plans
    /// beat the serve TTL.
    pub fn usage_entries_by_account(
        &self,
        fetch: Option<&BTreeSet<String>>,
        scheduled: bool,
    ) -> Result<BTreeMap<String, UsageEntry>> {
        let info = self.build_accounts_info()?;
        self.collect_usage_entries(&info, fetch, scheduled)
    }

    /// `cache/subscription_plans.json`.
    pub fn subscription_store(&self) -> PlanStore {
        PlanStore::new(
            &self.env,
            &self
                .backup_dir
                .join("cache")
                .join(subscription::PLAN_FILENAME),
        )
    }

    /// Per-slot plan records as stored. Touches no credential or network.
    pub fn stored_subscription_plans(
        &self,
        accounts_info: &[AccountInfoRow],
    ) -> BTreeMap<String, Value> {
        let records = self.subscription_store().load();
        accounts_info
            .iter()
            .filter_map(|row| {
                let key = subscription::identity_key(&row.email, Some(&row.org_uuid));
                records
                    .get(&key)
                    .filter(|r| subscription::valid_record(r))
                    .map(|r| (row.number.to_string(), r.clone()))
            })
            .collect()
    }

    /// The plans for one pass: an empty `fetch` set means no network
    /// eligibility, for plans too.
    pub fn plans_for_pass(
        &self,
        accounts_info: &[AccountInfoRow],
        fetch: Option<&BTreeSet<String>>,
    ) -> Result<BTreeMap<String, Value>> {
        if fetch.is_some_and(BTreeSet::is_empty) {
            return Ok(self.stored_subscription_plans(accounts_info));
        }
        self.collect_subscription_plans(accounts_info)
    }

    /// Refresh due plans, for surfaces whose snapshots are store-only.
    pub fn refresh_subscription_plans(&self) -> Result<()> {
        let info = self.build_accounts_info()?;
        self.collect_subscription_plans(&info).map(|_| ())
    }

    /// Per-slot subscription plan record, refreshed on its own clock (#350).
    ///
    /// Independent of the usage collector: its own file, its own TTL, and
    /// attempted whether or not that slot's usage call just succeeded (a slot
    /// in usage backoff is exactly the one whose plan may have changed). Only
    /// an already-valid access token is used; a due slot without one keeps
    /// its last record and is retried next pass. A read that fails, or that
    /// belongs to another account, records when it may be repeated and
    /// changes nothing else. Network happens here with no lock held. Returns
    /// only slots with a usable record.
    pub fn collect_subscription_plans(
        &self,
        accounts_info: &[AccountInfoRow],
    ) -> Result<BTreeMap<String, Value>> {
        let store = self.subscription_store();
        let records = store.load();
        let data = self.get_sequence_data()?.unwrap_or_default();
        let mut updates = Map::new();
        for row in accounts_info {
            let num = row.number.to_string();
            let key = subscription::identity_key(&row.email, Some(&row.org_uuid));
            if !subscription::is_due(records.get(&key), self.now()) {
                continue;
            }
            let now = self.env.clock.now();
            let mut token = subscription::usable_access_token(Some(&row.credentials), now);
            if token.is_none() && !row.is_active {
                // The row was read before the usage pass, which may have
                // refreshed this slot since; the cached read still sees it.
                let creds = self.read_account_credentials_with(&num, &row.email, true);
                token = subscription::usable_access_token(Some(&creds), now);
            }
            let Some(token) = token else {
                continue;
            };
            let started_at = self.now();
            let fetched = subscription::fetch_plan(&self.env, &token, subscription::FETCH_TIMEOUT);
            let slot_uuid = accounts_of(&data)
                .and_then(|a| a.get(&num))
                .and_then(Value::as_object)
                .map(|r| str_field(r, "uuid").trim().to_owned())
                .unwrap_or_default();
            let mut update = Map::new();
            match &fetched.plan {
                Some(plan) if subscription::matches_slot(&fetched, &slot_uuid, &row.org_uuid) => {
                    update.insert("plan".into(), Value::Object(plan.clone()));
                    update.insert("fetchedAt".into(), Value::from(started_at));
                }
                _ => {
                    update.insert(
                        "retryAt".into(),
                        Value::from(subscription::next_retry_at(
                            started_at,
                            fetched.retry_after_s,
                        )),
                    );
                    update.insert("attemptedAt".into(), Value::from(started_at));
                }
            }
            updates.insert(key, Value::Object(update));
        }
        if !updates.is_empty() {
            match store.save(&updates) {
                Ok(()) => {}
                Err(e @ (Error::Io(_) | Error::Lock(_))) => {
                    log::debug!("Could not save subscription plans: {e:?}");
                }
                Err(e) => return Err(e),
            }
        }
        Ok(self.stored_subscription_plans(accounts_info))
    }

    /// One coherent snapshot of every managed account, for the interactive
    /// views: metadata, active-slot detection and usage entries all come
    /// from one pass, so the view never disagrees with itself. `fetch` as in
    /// [`Switcher::usage_entries_by_account`].
    pub fn accounts_snapshot(&self, fetch: Option<&BTreeSet<String>>) -> Result<AccountsSnapshot> {
        let info = self.build_accounts_info()?;
        let mut entries = self.collect_usage_entries(&info, fetch, false)?;
        let plans = self.plans_for_pass(&info, fetch)?;
        let seq = self.get_sequence_data()?.unwrap_or_default();
        let mut active_number = None;
        let mut accounts = Vec::new();
        for row in info {
            let n = row.number.to_string();
            if row.is_active {
                active_number = Some(n.clone());
            }
            accounts.push(AccountSnapshot {
                kind: self.account_kind(Some(&n))?.to_owned(),
                switchable: self.account_is_switchable(&n)?,
                usage: entries.remove(&n).unwrap_or_default(),
                disabled: Self::disabled_from_data(&seq, &n),
                fallback: Self::fallback_from_data(&seq, &n),
                login_expires_at: oauth::login_expires_at_epoch(&row.credentials),
                policy: Self::policy_from_data(&seq, &n),
                subscription_plan: plans.get(&n).cloned(),
                number: n,
                email: row.email,
                org_name: row.org_name,
                org_uuid: row.org_uuid,
                is_active: row.is_active,
                alias: row.alias,
            });
        }
        Ok(AccountsSnapshot {
            active_number,
            accounts,
            taken_at: self.now(),
        })
    }

    /// Per-slot `fetchedAt` from the usage store: a pure file read (no
    /// fetching, no credential access). The watch view diffs consecutive
    /// snapshots to flash rows whose usage just refreshed.
    pub fn usage_fetch_stamps(&self) -> Result<BTreeMap<String, Option<f64>>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        let identities: Identities = accounts_of(&data)
            .map(|accounts| {
                accounts
                    .iter()
                    .map(|(num, info)| {
                        let info = info.as_object();
                        let field =
                            |k| info.map(|i| str_field(i, k).to_owned()).unwrap_or_default();
                        (num.clone(), (field("email"), field("organizationUuid")))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // No models: only fetched_at is read, never scoped-window trust.
        Ok(self
            .usage_store
            .entries::<&str>(&identities, &[])
            .into_iter()
            .map(|(num, entry)| (num, entry.fetched_at))
            .collect())
    }

    /// Pin the switch lines and models poll planning keys on: a hosted auto
    /// engine sets them so cadence follows its effective, CLI-merged
    /// settings instead of the settings file.
    pub fn set_poll_policy_inputs(
        &self,
        threshold: f64,
        weekly_threshold: Option<f64>,
        models: Vec<String>,
    ) {
        *self
            .poll_inputs_override
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(PollInputs {
            threshold,
            weekly_threshold,
            models,
        });
    }

    /// Drop the hosted engine's pin, so planning falls back to the settings
    /// file (when the engine's screen closes, or a session threshold override
    /// would keep steering cadence after its engine is gone).
    pub fn clear_poll_policy_inputs(&self) {
        *self
            .poll_inputs_override
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Switch lines and configured models for poll planning: the hosting
    /// engine's pin when present, else the settings file (reloaded only when
    /// it changes: one stat per pass).
    pub fn poll_policy_inputs(&self) -> PollInputs {
        if let Some(pinned) = self
            .poll_inputs_override
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return pinned;
        }
        let stamp: SettingsStamp = settings_stamp(&self.backup_dir);
        let mut cache = self
            .poll_inputs_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_stamp, inputs)) = cache.as_ref()
            && *cached_stamp == stamp
        {
            return inputs.clone();
        }
        let loaded = load_settings(&self.backup_dir);
        let inputs = PollInputs {
            threshold: loaded.threshold,
            weekly_threshold: loaded.weekly_threshold,
            models: parse_model_names(loaded.model.as_deref()),
        };
        *cache = Some((stamp, inputs.clone()));
        inputs
    }

    /// The settings files' `usage` section (reloaded only when either
    /// changes).
    pub fn usage_settings(&self) -> UsageSettings {
        let stamp: SettingsStamp = settings_stamp(&self.backup_dir);
        let mut cache = self
            .usage_settings_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_stamp, settings)) = cache.as_ref()
            && *cached_stamp == stamp
        {
            return settings.clone();
        }
        let loaded = load_usage_settings(&self.backup_dir);
        *cache = Some((stamp, loaded.clone()));
        loaded
    }

    /// The usage-setting options of a usage fetch: `usage.requestLog`, and
    /// for a setup-token account `usage.headerProbe`, `usage.fableProbe` and
    /// the account's stored reading (which tells the probe a per-model bucket
    /// is spent and not to be asked about again yet).
    pub fn probe_options<'a>(&self, last_usage: Option<&'a Value>) -> FetchOptions<'a> {
        let usage = self.usage_settings();
        FetchOptions {
            header_probe: usage.header_probe,
            scoped_probe: usage.fable_probe,
            last_usage,
            request_log: usage.request_log,
            printer: self.console.printer,
            ..FetchOptions::default()
        }
    }
}
