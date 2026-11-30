//! Subscription plan per account, for display only. Ports `subscription.py`.
//!
//! The plan comes from `GET /api/oauth/profile`, the same endpoint
//! `OAuthClient::fetch_oauth_profile` calls to resolve identity. That call
//! keeps only the identity; the response carries more, of which five
//! `organization` fields are kept here.
//!
//! Measured shapes, one account each:
//!
//! | state                | status   | rate_limit_tier        | billing_type        |
//! |----------------------|----------|------------------------|---------------------|
//! | active Max           | active   | default_claude_max_20x | stripe_subscription |
//! | cancelled, in period | active   | default_claude_max_20x | stripe_subscription |
//! | lapsed               | canceled | default_claude_ai      | none                |
//!
//! 2026-11-07: an Ultra account carries `default_claude_max_20x`, organization
//! type `claude_max` and `plan_display_name` "Ultra", so the tier alone does
//! not name the plan. An Enterprise seat carries `default_claude_zero` and no
//! plan name, so its organization type claims the label.
//!
//! `subscription_status` does not move at cancellation, only at lapse, so a
//! cancelled-but-still-running subscription is indistinguishable from one
//! that will renew. That is why renewal is not shown. Expired is `canceled`
//! together with the free tier: both, so neither field alone can mark an
//! account.
//!
//! Paced on its own clock and stored in its own file, never through the usage
//! store. The usage endpoint is rate limited and backs off per account; a plan
//! refresh riding on it would freeze an old label behind exactly the accounts
//! most likely to have changed plan, the ones whose usage calls are failing.
//!
//! A refresh only ever uses an access token that is already valid. This
//! module never refreshes a token itself: rotating an inactive slot's refresh
//! token without persisting the result would leave that slot holding a
//! consumed token. The usage collector refreshes tokens on its own schedule,
//! and a due plan whose token is not valid yet waits for the next pass.
//!
//! A response is only believed once its account and organization UUIDs match
//! the slot: the token in a slot is not proof of whose it is. A failed or
//! mismatched read sets `retryAt` beside the record and leaves `fetchedAt`
//! alone, so the label keeps the age of the last real reading and the
//! endpoint is not asked again on every snapshot.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value};

use crate::http::{self, Request};
use crate::locking::{DEFAULT_TIMEOUT, FileLock};
use crate::oauth::{self, FetchError};
use crate::settings::atomic_write_json;
use crate::{Env, Result};

pub const PROFILE_URL: &str = oauth::OAUTH_PROFILE_URL;
pub const PLAN_FILENAME: &str = "subscription_plans.json";
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Plans change on a billing cadence, not a usage one. Six hours keeps a
/// lapse visible the same day at one profile call per account four times a
/// day.
pub const PLAN_TTL_S: f64 = 6.0 * 3600.0;

/// After a failed read: at least this long, longer if the server says so. A
/// Retry-After of 0 is real on this API, so it cannot be the only floor.
pub const FAILURE_RETRY_S: f64 = 15.0 * 60.0;
/// Ceiling on any wait, and the bound past which a stored `retryAt` is clock
/// skew.
pub const MAX_RETRY_S: f64 = 24.0 * 3600.0;

pub const FREE_TIER: &str = "default_claude_ai";

/// Labels for a record with no `planDisplayName` (the server sent none, or
/// the record predates the name and is refetched on the next pass allowed to
/// read it), and where the server's name is only a prefix of the label ("Max"
/// vs "Max 5x"). Only observed values: an unknown tier falls back to the raw
/// string, since a wrong "Pro" is worse than an honest "default_claude_pro".
const TIER_LABELS: &[(&str, &str)] = &[
    ("default_claude_ai", "Free"),
    ("default_claude_max_5x", "Max 5x"),
    ("default_claude_max_20x", "Max 20x"),
];

/// A seat on a Team or Enterprise organization is not a personal
/// subscription, whatever rate tier the seat carries, so the organization
/// type wins where it is known. `claude_pro` likewise: a paying Pro
/// subscription reports the default rate-limit bucket (`default_claude_ai`),
/// which is also what a lapsed account falls back to, so the tier alone would
/// print "Free" for a subscriber who pays.
const ORG_TYPE_LABELS: &[(&str, &str)] = &[
    ("claude_team", "Team"),
    ("claude_enterprise", "Enterprise"),
    ("claude_pro", "Pro"),
];

const KEPT_FIELDS: &[(&str, &str)] = &[
    ("organization_type", "organizationType"),
    ("billing_type", "billingType"),
    ("subscription_status", "subscriptionStatus"),
    ("plan_display_name", "planDisplayName"),
];

fn lookup(table: &[(&str, &'static str)], key: Option<&str>) -> Option<&'static str> {
    let key = key?;
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// One profile read. `plan` is `None` on any failure.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlanFetch {
    pub plan: Option<Map<String, Value>>,
    pub account_uuid: String,
    pub organization_uuid: String,
    pub retry_after_s: Option<f64>,
}

/// Read the plan fields of `/api/oauth/profile`.
///
/// Requires a non-empty `rate_limit_tier`, the field every label derives
/// from; a response without one is treated as no answer rather than as a plan
/// with nothing in it. Must not be called while a credential or config lock
/// is held, the same rule as every other network call.
pub fn fetch_plan(env: &Env, access_token: &str, timeout: Duration) -> PlanFetch {
    fetch_plan_at(env, PROFILE_URL, access_token, timeout)
}

pub(crate) fn fetch_plan_at(
    env: &Env,
    url: &str,
    access_token: &str,
    timeout: Duration,
) -> PlanFetch {
    let req = Request::get(url, timeout)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Content-Type", "application/json")
        .header("User-Agent", oauth::USER_AGENT);
    // Display only: no failure ever surfaces beyond a debug line.
    let failed = |e: FetchError| {
        let (kind, retry_after_s) = oauth::classify_usage_error(&e);
        log::debug!("Plan fetch failed: {kind}");
        PlanFetch {
            retry_after_s,
            ..Default::default()
        }
    };
    let resp = match http::send(env, &req) {
        Ok(r) => r,
        Err(t) => return failed(FetchError::Transport(t)),
    };
    if !(200..300).contains(&resp.status) {
        return failed(FetchError::Status(resp));
    }
    let data: Value = match resp.body {
        Err(t) => return failed(FetchError::Transport(t)),
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return failed(FetchError::BadResponse("not JSON".into())),
        },
    };
    let Some(organization) = data.get("organization").and_then(Value::as_object) else {
        return PlanFetch::default();
    };
    let Some(tier) = organization
        .get("rate_limit_tier")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return PlanFetch::default();
    };
    let mut plan = Map::new();
    plan.insert("tier".into(), Value::String(tier.into()));
    for (source, key) in KEPT_FIELDS {
        if let Some(value) = organization
            .get(*source)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            plan.insert((*key).into(), Value::String(value.into()));
        }
    }
    // Always present (null if unsent): is_due reads a missing key as an old
    // record.
    plan.entry("planDisplayName").or_insert(Value::Null);
    let uuid_of = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_owned();
    PlanFetch {
        plan: Some(plan),
        account_uuid: uuid_of(data.get("account").and_then(|a| a.get("uuid"))),
        organization_uuid: uuid_of(organization.get("uuid")),
        retry_after_s: None,
    }
}

/// Whether a read provably belongs to the slot it was made for.
///
/// Every UUID the slot records must match, and at least one must exist: a
/// slot recording neither cannot confirm anything, so it shows no plan rather
/// than one that may be another account's.
pub fn matches_slot(fetched: &PlanFetch, account_uuid: &str, org_uuid: &str) -> bool {
    let expected: Vec<(&str, &str)> = [
        (account_uuid, fetched.account_uuid.as_str()),
        (org_uuid, fetched.organization_uuid.as_str()),
    ]
    .into_iter()
    .filter(|(recorded, _)| !recorded.is_empty())
    .collect();
    !expected.is_empty() && expected.iter().all(|(recorded, seen)| recorded == seen)
}

/// When a failed read may be repeated.
pub fn next_retry_at(now: f64, retry_after_s: Option<f64>) -> f64 {
    let wait = FAILURE_RETRY_S.max(retry_after_s.unwrap_or(0.0));
    now + wait.min(MAX_RETRY_S)
}

/// Human label: the organization type where known, else the server's plan
/// name, else the tier's label, else the raw tier.
pub fn plan_label(plan: Option<&Map<String, Value>>) -> Option<String> {
    let plan = plan.filter(|p| !p.is_empty())?;
    if let Some(label) = lookup(
        ORG_TYPE_LABELS,
        plan.get("organizationType").and_then(Value::as_str),
    ) {
        return Some(label.into());
    }
    let tier = plan.get("tier").and_then(Value::as_str);
    let label = lookup(TIER_LABELS, tier).or(tier);
    // The server's name wins unless the table names the same plan more
    // precisely ("Max" vs "Max 5x"); Ultra shares the Max 20x tier string.
    if let Some(name) = plan.get("planDisplayName").and_then(Value::as_str)
        && !name.is_empty()
        && !label.is_some_and(|l| l.starts_with(name))
    {
        return Some(name.into());
    }
    label.map(str::to_owned)
}

/// A subscription that has lapsed: `canceled` AND back on the free tier.
pub fn is_expired(plan: Option<&Map<String, Value>>) -> bool {
    plan.is_some_and(|p| {
        !p.is_empty()
            && p.get("subscriptionStatus").and_then(Value::as_str) == Some("canceled")
            && p.get("tier").and_then(Value::as_str) == Some(FREE_TIER)
    })
}

/// Store key. Identity, not slot number: `swap`/`move` renumber slots.
pub fn identity_key(email: &str, org_uuid: Option<&str>) -> String {
    format!("{email}\n{}", org_uuid.unwrap_or_default())
}

/// The access token in `credentials` if it is present and unexpired.
pub fn usable_access_token(credentials: Option<&str>, now: SystemTime) -> Option<String> {
    let blob = oauth::extract_oauth_data(credentials.filter(|c| !c.is_empty())?)?;
    let token = blob
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())?;
    if oauth::is_oauth_token_expired(blob.get("expiresAt"), now) {
        return None;
    }
    Some(token.to_owned())
}

/// A JSON number, not a bool (`isinstance(v, (int, float))` without `bool`).
fn number(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

/// A stored record with a plan carrying a string tier and a numeric
/// `fetchedAt`.
pub fn valid_record(record: &Value) -> bool {
    record
        .get("plan")
        .and_then(Value::as_object)
        .is_some_and(|p| p.get("tier").is_some_and(Value::is_string))
        && number(record.get("fetchedAt")).is_some()
}

/// [`is_due_within`] at [`PLAN_TTL_S`].
pub fn is_due(record: Option<&Value>, now: f64) -> bool {
    is_due_within(record, now, PLAN_TTL_S)
}

/// Whether a record needs refreshing. A future stamp is clock skew: refresh.
///
/// A live `retryAt` holds the read back whatever the age of the plan; one
/// further out than any wait this module sets is skew and is ignored.
pub fn is_due_within(record: Option<&Value>, now: f64, ttl: f64) -> bool {
    let Some(record) = record.filter(|r| r.is_object()) else {
        return true;
    };
    if let Some(retry_at) = number(record.get("retryAt"))
        && now < retry_at
        && retry_at <= now + MAX_RETRY_S
    {
        return false;
    }
    if !valid_record(record) {
        return true;
    }
    // Stored before the name was kept.
    if record["plan"].get("planDisplayName").is_none() {
        return true;
    }
    let fetched_at = number(record.get("fetchedAt")).expect("valid_record checked it");
    fetched_at > now || now - fetched_at >= ttl
}

/// A stored stamp that may take part in ordering: a number no later than
/// `now`. A stamp ahead of the clock was written before the clock was set
/// back; it says nothing about recency, so it is treated as absent.
fn past_stamp(record: &Map<String, Value>, key: &str, now: f64) -> Option<f64> {
    number(record.get(key)).filter(|v| *v <= now)
}

/// One key of a save. The newer reading wins, whichever process lands last.
///
/// `update` is a success (`plan`, `fetchedAt`) or a failure (`retryAt`,
/// `attemptedAt`). Both are stamped before their request went out, so an
/// answer slow to arrive cannot pass for a newer one, and an older failure
/// cannot shorten the wait a newer one set. A stored stamp ahead of `now` is
/// clock skew and never outranks the update: [`is_due`] asks for a fresh read
/// of such a record, and that read has to be allowed to land, or the old
/// label would stand while the endpoint was asked on every pass.
fn merge(existing: Option<&Value>, update: &Value, now: f64) -> Value {
    let empty = Map::new();
    let current = existing.and_then(Value::as_object).unwrap_or(&empty);
    let fetched = if existing.is_some_and(valid_record) {
        past_stamp(current, "fetchedAt", now)
    } else {
        None
    };
    let attempted = past_stamp(current, "attemptedAt", now);
    let stamp = |key: &str| number(update.get(key)).unwrap_or(f64::NEG_INFINITY);
    let Some(update_map) = update.as_object() else {
        return Value::Object(current.clone());
    };
    if update_map.contains_key("plan") {
        let update_fetched = stamp("fetchedAt");
        if fetched.is_some_and(|f| f > update_fetched) {
            return Value::Object(current.clone());
        }
        if attempted.is_some_and(|a| a > update_fetched) {
            let mut merged = update_map.clone();
            merged.insert(
                "retryAt".into(),
                current.get("retryAt").cloned().unwrap_or(Value::Null),
            );
            merged.insert(
                "attemptedAt".into(),
                current.get("attemptedAt").cloned().unwrap_or(Value::Null),
            );
            return Value::Object(merged);
        }
        return update.clone();
    }
    let update_attempted = stamp("attemptedAt");
    if fetched.is_some_and(|f| f >= update_attempted)
        || attempted.is_some_and(|a| a > update_attempted)
    {
        return Value::Object(current.clone());
    }
    let mut merged = current.clone();
    for (k, v) in update_map {
        merged.insert(k.clone(), v.clone());
    }
    Value::Object(merged)
}

/// `subscription_plans.json`: `{identity_key: record}`.
///
/// `list`, `watch` and the auto view may refresh at once. `save` holds a lock
/// across its read/merge/write, and only that: the network calls happen
/// before it, so the lock is short and never waits on a slow response.
#[derive(Debug, Clone)]
pub struct PlanStore {
    env: Env,
    path: PathBuf,
}

impl PlanStore {
    pub fn new(env: &Env, path: &Path) -> Self {
        PlanStore {
            env: env.clone(),
            path: path.to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Map<String, Value> {
        let Ok(bytes) = std::fs::read(&self.path) else {
            return Map::new();
        };
        match serde_json::from_slice(&bytes) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        }
    }

    pub fn save(&self, updates: &Map<String, Value>) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            self.env.check_write(parent)?;
            std::fs::create_dir_all(parent)?;
        }
        let mut lock_name = self.path.file_name().unwrap_or_default().to_owned();
        lock_name.push(".lock");
        let _lock = FileLock::hold(
            &self.env,
            &self.path.with_file_name(lock_name),
            DEFAULT_TIMEOUT,
        )?;
        // Read the clock under the lock: a record another writer landed while
        // this one waited carries a stamp later than a clock read before the
        // wait, and would be mistaken for skew and overwritten.
        let now = oauth::epoch_secs(self.env.clock.now());
        let mut merged = self.load();
        for (key, update) in updates {
            let value = merge(merged.get(key), update, now);
            merged.insert(key.clone(), value);
        }
        atomic_write_json(&self.env, &self.path, &merged)
    }
}

#[cfg(test)]
mod tests;
