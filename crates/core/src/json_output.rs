//! The `--json` output contract: schema-v1 payloads for `list`, `status` and
//! `switch`. Ports `json_output.py`, plus the payload builders of
//! `switcher.py` (`_build_list_payload`, `_build_status_payload`,
//! `_switch_result_from_op`, `_switch_noop`) as pure functions over the data
//! the switcher gathers.
//!
//! Field names are camelCase, matching the export envelope. Optional fields
//! are additive: present only when they say something, so a consumer keyed on
//! the base schema is unaffected. Payloads are built as JSON values here; the
//! CLI does the single `pyjson::dumps`. The Python repo's
//! `docs/json-output.md` is the reference for every field.
//!
//! `fallback` on an account row is additive in the same way as `disabled`:
//! `true` when the slot is a fallback account, absent otherwise.
//!
//! Timestamps derived from an epoch (`usageFetchedAt`, `usageRetryAt`, ...)
//! are written as `YYYY-MM-DDTHH:MM:SSZ`. An epoch outside the years 1-9999,
//! on which Python raises, leaves its field out.

use std::time::SystemTime;

use serde_json::{Map, Value, json};

use crate::models::{AccountPolicy, ValueError};
use crate::oauth::{self, epoch_secs};
use crate::usage_store::{Decision, UsageEntry};
use crate::{pace, poll_policy, pyjson, subscription};

/// Bump only on a breaking change to any payload shape. Scripts key off this.
pub const SCHEMA_VERSION: i64 = 1;

// Sentinel entries the usage collector yields in place of a reading. Kept here
// so the human renderer and the JSON projection agree.

/// The slot has no stored credential.
pub const USAGE_NO_CREDENTIALS: &str = "no credentials";
/// The active token expired and its refresh was deferred this pass (lock
/// contention, unattributable lineage, a failed persist; retried
/// automatically), or a live session's credential was refused, which only
/// that session may renew.
pub const USAGE_TOKEN_EXPIRED: &str = "token expired";
/// A managed API-key account: no subscription quota to fetch.
pub const USAGE_API_KEY: &str = "api key";
/// The active account's macOS Keychain was unreadable (locked, denied, timed
/// out) with no plaintext fallback: distinct from an empty slot, so the user
/// is not sent to re-login for nothing.
pub const USAGE_KEYCHAIN_UNAVAILABLE: &str = "keychain unavailable";
/// The stored refresh-token lineage is dead (repeated `invalid_grant`): the
/// account is quarantined from fetching until a re-login replaces it. Only
/// the user can fix this, unlike "token expired".
pub const USAGE_RELOGIN_REQUIRED: &str = "re-login needed";
/// The profile proved the live credential belongs to a different account than
/// the slot's identity (a foreign credential under a stale config). Its quota
/// is not this slot's; a switch repairs the drift, so auto-switch treats the
/// active as unknown-headroom and fails over.
pub const USAGE_FOREIGN_CREDENTIAL: &str = "foreign credential";

fn num(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
}

/// `datetime.fromtimestamp(t, utc).isoformat(timespec="seconds")` with `Z`.
/// `YYYY-MM-DDTHH:MM:SSZ` for an epoch; `None` outside the years 1-9999.
pub fn timestamp(epoch_s: f64) -> Option<String> {
    let iso = oauth::iso_from_ts(epoch_s)?;
    Some(format!("{}Z", &iso[..19]))
}

fn insert_timestamp(out: &mut Map<String, Value>, key: &str, epoch_s: f64) {
    if let Some(ts) = timestamp(epoch_s) {
        out.insert(key.into(), ts.into());
    }
}

/// `countdown`/`clock` recomputed from `resets_at` at serialization time (the
/// store may serve a measurement hours after its fetch); a window without
/// `resets_at` falls back to its fetch-time strings.
fn insert_reset_strings(out: &mut Map<String, Value>, entry: &Map<String, Value>, now: SystemTime) {
    if let Some((countdown, clock)) = oauth::fresh_reset_strings(entry, now) {
        out.insert("countdown".into(), countdown.into());
        out.insert("clock".into(), clock.into());
    }
}

/// A 5h/7d window, raw `resetsAt` preserved.
fn window_to_json(entry: &Map<String, Value>, now: SystemTime) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "pct".into(),
        entry.get("pct").cloned().unwrap_or(Value::Null),
    );
    if let Some(resets_at) = entry.get("resets_at") {
        out.insert("resetsAt".into(), resets_at.clone());
    }
    insert_reset_strings(&mut out, entry, now);
    out
}

/// Weekly-window pace fields: emitted only when pace is computable and not
/// suppressed (see [`pace::compute_pace`]). `projectedExhaustionAt` is a
/// linear ETA, with wide error bars against real, bursty usage, so it is kept
/// out of every human-facing view and appears only here.
fn pace_fields(entry: &Value, fetched_at: Option<f64>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(fetched_at) = fetched_at else {
        return out;
    };
    let Some(result) = pace::compute_pace(Some(entry), Some(fetched_at)) else {
        return out;
    };
    out.insert(
        "expectedPct".into(),
        num(pyjson::round_ndigits(result.expected_pct, 1)),
    );
    out.insert("aheadOfPace".into(), result.ahead.into());
    if let Some(eta) = pace::projected_exhaustion_ts(&result, fetched_at) {
        insert_timestamp(&mut out, "projectedExhaustionAt", eta);
    }
    if let Some(will_last) = pace::will_last_to_reset(&result) {
        out.insert("willLastToReset".into(), will_last.into());
    }
    out
}

/// A 7d or scoped window, with pace fields layered in.
fn weekly_window_to_json(
    entry: &Value,
    fetched_at: Option<f64>,
    now: SystemTime,
) -> Option<Map<String, Value>> {
    let mut out = window_to_json(entry.as_object()?, now);
    out.extend(pace_fields(entry, fetched_at));
    Some(out)
}

/// A per-model scoped weekly window, carrying its model name. `probeAfter`
/// marks a row the header probe read as spent and keeps until then instead of
/// asking again; it survives export so an importing machine keeps it too.
fn scoped_window_to_json(
    entry: &Value,
    fetched_at: Option<f64>,
    now: SystemTime,
) -> Option<Map<String, Value>> {
    let mut out = weekly_window_to_json(entry, fetched_at, now)?;
    out.insert(
        "name".into(),
        entry.get("name").cloned().unwrap_or(Value::Null),
    );
    if let Some(probe_after) = entry.get("probe_after") {
        out.insert("probeAfter".into(), probe_after.clone());
    }
    Some(out)
}

/// The internal usage reading as its camelCase JSON projection.
///
/// Sub-keys are emitted only when present in the source (the API does not
/// always return every window or pay-as-you-go spend). `fetched_at` is the
/// measurement's fetch time; passing it adds pace fields to the weekly
/// windows (`seven_day`, `scoped`) only, never `five_hour`. A window that is
/// not an object is left out.
pub fn usage_to_json(
    usage: &Map<String, Value>,
    fetched_at: Option<f64>,
    now: SystemTime,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(w) = usage.get("five_hour").and_then(Value::as_object) {
        out.insert("fiveHour".into(), window_to_json(w, now).into());
    }
    if let Some(w) = usage
        .get("seven_day")
        .and_then(|w| weekly_window_to_json(w, fetched_at, now))
    {
        out.insert("sevenDay".into(), w.into());
    }
    if let Some(spend) = usage.get("spend").and_then(Value::as_object) {
        let mut spend_out = Map::new();
        for key in ["used", "limit", "pct", "currency"] {
            spend_out.insert(key.into(), spend.get(key).cloned().unwrap_or(Value::Null));
        }
        if let Some(resets_at) = spend.get("resets_at") {
            spend_out.insert("resetsAt".into(), resets_at.clone());
        }
        insert_reset_strings(&mut spend_out, spend, now);
        out.insert("spend".into(), spend_out.into());
    }
    if let Some(scoped) = usage.get("scoped").and_then(Value::as_array) {
        let rows: Vec<Value> = scoped
            .iter()
            .filter_map(|w| scoped_window_to_json(w, fetched_at, now))
            .map(Value::Object)
            .collect();
        out.insert("scoped".into(), rows.into());
    }
    // A setup-token header-probe reading: its completeness and any refusal
    // decide whether it may gate auto-switching, so both survive export.
    if usage.get("source").and_then(Value::as_str) == Some(oauth::USAGE_SOURCE_HEADERS) {
        out.insert("source".into(), oauth::USAGE_SOURCE_HEADERS.into());
    }
    if let Some(rejected) = usage.get("rejected").and_then(Value::as_object) {
        let field = |k: &str| rejected.get(k).cloned().unwrap_or(Value::Null);
        out.insert(
            "rejected".into(),
            json!({"retryAfterS": field("retry_after_s"), "resetsAt": field("resets_at")}),
        );
    }
    out
}

/// A finite JSON number that is not a boolean.
fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn refuse(msg: impl Into<String>) -> ValueError {
    ValueError(msg.into())
}

/// One JSON window back to the internal shape, fetch-time strings rebuilt.
/// `nullable` admits `"pct": null`, which [`usage_to_json`] emits for a 5h/7d
/// window the API reported without a utilization figure.
fn window_from_json(
    window: &Value,
    label: &str,
    nullable: bool,
    now: SystemTime,
) -> Result<Map<String, Value>, ValueError> {
    let window = window
        .as_object()
        .ok_or_else(|| refuse(format!("{label} must be an object")))?;
    let pct = window.get("pct");
    let pct_value = if nullable && pct == Some(&Value::Null) {
        Value::Null
    } else {
        match number(pct) {
            Some(f) if f >= 0.0 => num(f),
            _ => {
                let or_null = if nullable { " or null" } else { "" };
                return Err(refuse(format!(
                    "{label}.pct must be a non-negative number{or_null}"
                )));
            }
        }
    };
    let mut out = Map::new();
    out.insert("pct".into(), pct_value);
    match window.get("resetsAt") {
        None | Some(Value::Null) => {}
        Some(Value::String(resets_at)) => {
            let (countdown, clock) = oauth::format_reset(resets_at, now).map_err(|_| {
                refuse(format!(
                    "{label}.resetsAt is not an ISO-8601 time: {}",
                    pyjson::str_repr(resets_at)
                ))
            })?;
            out.insert("countdown".into(), countdown.into());
            out.insert("clock".into(), clock.into());
            out.insert("resets_at".into(), resets_at.clone().into());
        }
        Some(_) => {
            return Err(refuse(format!(
                "{label}.resetsAt must be an ISO-8601 string"
            )));
        }
    }
    Ok(out)
}

/// Read a `usage` object from `list --json` back into the internal reading.
///
/// The inverse of [`usage_to_json`] for what the API measured: `pct`,
/// `resetsAt`, the spend amounts and the scoped model names. Everything
/// derived at serialization (countdown, clock, pace fields) is dropped, and
/// the fetch-time strings are rebuilt from `resets_at`, giving the shape
/// `oauth::build_usage_result` stores. A 5h/7d window's `pct` may be `null`,
/// except in a `source: headers` document, which the probe never produces
/// that way. Anything malformed is refused, so an importer can refuse a
/// document before writing any of it.
pub fn usage_from_json(usage: &Value, now: SystemTime) -> Result<Map<String, Value>, ValueError> {
    let usage = usage
        .as_object()
        .ok_or_else(|| refuse("usage must be an object"))?;
    let mut out = Map::new();
    if let Some(w) = usage.get("fiveHour") {
        out.insert(
            "five_hour".into(),
            window_from_json(w, "fiveHour", true, now)?.into(),
        );
    }
    if let Some(w) = usage.get("sevenDay") {
        out.insert(
            "seven_day".into(),
            window_from_json(w, "sevenDay", true, now)?.into(),
        );
    }
    if let Some(spend) = usage.get("spend") {
        let mut out_spend = window_from_json(spend, "spend", false, now)?;
        for key in ["used", "limit"] {
            let f = number(spend.get(key))
                .ok_or_else(|| refuse(format!("spend.{key} must be a number")))?;
            out_spend.insert(key.into(), num(f));
        }
        let currency = spend
            .get("currency")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("spend.currency must be a string"))?;
        out_spend.insert("currency".into(), currency.into());
        out.insert("spend".into(), out_spend.into());
    }
    if let Some(scoped) = usage.get("scoped") {
        let scoped = scoped
            .as_array()
            .ok_or_else(|| refuse("scoped must be a list"))?;
        let mut rows = Vec::new();
        for (i, window) in scoped.iter().enumerate() {
            let label = format!("scoped[{i}]");
            let mut entry = window_from_json(window, &label, false, now)?;
            let name = window
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| refuse(format!("{label}.name must be a non-empty string")))?;
            match window.get("probeAfter") {
                None | Some(Value::Null) => {}
                Some(Value::String(p)) if poll_policy::parse_reset_ts(Some(p)).is_some() => {
                    entry.insert("probe_after".into(), p.clone().into());
                }
                Some(_) => {
                    return Err(refuse(format!(
                        "{label}.probeAfter must be an ISO-8601 time"
                    )));
                }
            }
            let mut row = Map::new();
            row.insert("name".into(), name.into());
            row.extend(entry);
            rows.push(Value::Object(row));
        }
        out.insert("scoped".into(), rows.into());
    }
    if let Some(rejected) = usage.get("rejected") {
        let rejected = rejected
            .as_object()
            .ok_or_else(|| refuse("rejected must be an object"))?;
        let retry_after = rejected.get("retryAfterS").cloned().unwrap_or(Value::Null);
        if !retry_after.is_null() && number(Some(&retry_after)).is_none() {
            return Err(refuse("rejected.retryAfterS must be a number or null"));
        }
        let resets_at = rejected.get("resetsAt").cloned().unwrap_or(Value::Null);
        if !resets_at.is_null() && !resets_at.is_string() {
            return Err(refuse(
                "rejected.resetsAt must be an ISO-8601 string or null",
            ));
        }
        out.insert(
            "rejected".into(),
            json!({"retry_after_s": retry_after, "resets_at": resets_at}),
        );
    }
    if out.is_empty() {
        return Err(refuse("usage carries no windows"));
    }
    if usage.get("source").and_then(Value::as_str) == Some(oauth::USAGE_SOURCE_HEADERS) {
        // The header probe never reports a window without a figure, and one
        // would pass the completeness check while contributing no window.
        for (key, label) in [("five_hour", "fiveHour"), ("seven_day", "sevenDay")] {
            if out.get(key).and_then(|w| w.get("pct")) == Some(&Value::Null) {
                return Err(refuse(format!(
                    "{label}.pct cannot be null in a headers reading"
                )));
            }
        }
        out.insert("source".into(), oauth::USAGE_SOURCE_HEADERS.into());
    }
    Ok(out)
}

/// A collected usage entry as `(usageStatus, usage)`.
///
/// The entry is a reading (`ok`), one of the sentinels above, or `None` when
/// the fetch failed (`unavailable`). An unknown sentinel reads as
/// `no_credentials`. `fetched_at` feeds the weekly pace fields.
pub fn usage_fields(
    entry: Option<Decision<'_>>,
    fetched_at: Option<f64>,
    now: SystemTime,
) -> (&'static str, Option<Map<String, Value>>) {
    match entry {
        Some(Decision::Usage(Value::Object(usage))) => {
            ("ok", Some(usage_to_json(usage, fetched_at, now)))
        }
        Some(Decision::Sentinel(s)) => (
            match s {
                USAGE_TOKEN_EXPIRED => "token_expired",
                USAGE_API_KEY => "api_key",
                USAGE_KEYCHAIN_UNAVAILABLE => "keychain_unavailable",
                USAGE_RELOGIN_REQUIRED => "relogin_required",
                USAGE_FOREIGN_CREDENTIAL => "foreign_credential",
                _ => "no_credentials",
            },
            None,
        ),
        _ => ("unavailable", None),
    }
}

/// A minimal account reference, used for switch `from`/`to`.
pub fn account_ref(number: Option<i64>, email: &str) -> Value {
    json!({"number": number, "email": email})
}

/// `usageFetchedAt`/`usageAgeSeconds`: how old the served `usage`
/// measurement is (the store may serve last-good data on fetch failure).
/// Emitted under these names only alongside a non-null `usage`;
/// [`last_good_usage_fields`] reuses them as `lastGoodFetchedAt`/
/// `lastGoodAgeSeconds` for null-`usage` rows.
pub fn usage_freshness_fields(fetched_at: Option<f64>, age_s: Option<f64>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(fetched_at) = fetched_at else {
        return out;
    };
    insert_timestamp(&mut out, "usageFetchedAt", fetched_at);
    if let Some(age) = age_s {
        out.insert("usageAgeSeconds".into(), num(pyjson::round_ndigits(age, 1)));
    }
    out
}

/// `usageError`/`usageRetryAt` for a row that is `unavailable` with nothing
/// else to say for itself: the last fetch failure by kind (`http-429`,
/// `timeout`, ...) and, while the store is backing off from it, when the next
/// attempt is due. Every other status already explains the null `usage`.
pub fn usage_failure_fields(
    status: &str,
    last_error: Option<&str>,
    backoff_until: Option<f64>,
) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(last_error) = last_error.filter(|e| !e.is_empty()) else {
        return out;
    };
    if status != "unavailable" {
        return out;
    }
    out.insert("usageError".into(), last_error.into());
    if let Some(until) = backoff_until {
        insert_timestamp(&mut out, "usageRetryAt", until);
    }
    out
}

/// Display-grade last-good usage, kept apart from the decision-grade `usage`.
pub fn last_good_usage_fields(
    usage: Option<&Value>,
    fetched_at: Option<f64>,
    age_s: Option<f64>,
    now: SystemTime,
) -> Map<String, Value> {
    let mut out = Map::new();
    let (Some(Value::Object(usage)), Some(_)) = (usage, fetched_at) else {
        return out;
    };
    let freshness = usage_freshness_fields(fetched_at, age_s);
    out.insert(
        "lastGoodUsage".into(),
        usage_to_json(usage, fetched_at, now).into(),
    );
    if let Some(ts) = freshness.get("usageFetchedAt") {
        out.insert("lastGoodFetchedAt".into(), ts.clone());
    }
    if let Some(age) = freshness.get("usageAgeSeconds") {
        out.insert("lastGoodAgeSeconds".into(), age.clone());
    }
    out
}

/// A stored plan record (`subscription::PlanStore` shape) as JSON: label, raw
/// fields, expiry and age. `fetchedAt` is always present, so a script can
/// tell a plan fetched this morning from one that has not refreshed in days
/// and decide for itself how far to trust `expired`.
pub fn subscription_plan_fields(record: &Value) -> Map<String, Value> {
    let empty = Map::new();
    let plan = record
        .get("plan")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut out = Map::new();
    out.insert(
        "label".into(),
        subscription::plan_label(Some(plan)).map_or(Value::Null, Value::from),
    );
    out.insert(
        "tier".into(),
        plan.get("tier").cloned().unwrap_or(Value::Null),
    );
    for key in ["organizationType", "billingType", "subscriptionStatus"] {
        if let Some(v) = plan.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(name) = plan
        .get("planDisplayName")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
    {
        out.insert("planDisplayName".into(), name.into());
    }
    out.insert(
        "expired".into(),
        subscription::is_expired(Some(plan)).into(),
    );
    if let Some(fetched_at) = number(record.get("fetchedAt")) {
        insert_timestamp(&mut out, "fetchedAt", fetched_at);
    }
    out
}

/// Everything one `list` row is built from. [`Default`] is the bare row:
/// unavailable usage, no optional fields.
#[derive(Debug, Clone, Default)]
pub struct AccountRow<'a> {
    pub number: i64,
    pub email: &'a str,
    pub org_name: &'a str,
    pub org_uuid: &'a str,
    pub active: bool,
    /// The decision-grade entry ([`UsageEntry::decision_value`]).
    pub usage_entry: Option<Decision<'a>>,
    pub usage_fetched_at: Option<f64>,
    pub usage_age_s: Option<f64>,
    pub last_good_usage: Option<&'a Value>,
    pub last_error: Option<&'a str>,
    /// The live backoff only; a lapsed one is the caller's to withhold.
    pub backoff_until: Option<f64>,
    pub alias: &'a str,
    pub disabled: bool,
    pub fallback: bool,
    pub policy: AccountPolicy,
    /// `oauth::login_expires_at_iso` of the slot's stored credential.
    pub login_expires_at: Option<&'a str>,
    pub subscription_plan: Option<&'a Value>,
}

impl<'a> AccountRow<'a> {
    /// Fill the usage fields from a store entry, as `list` does: JSON carries
    /// the decision-grade value (last-good only while it is recent enough to
    /// act on, else unavailable), so a script keying on `usageStatus == "ok"`
    /// never acts on arbitrarily old data. `now` is epoch seconds.
    pub fn with_entry(self, entry: &'a UsageEntry, now: f64) -> Self {
        AccountRow {
            usage_entry: entry.decision_value(),
            usage_fetched_at: entry.fetched_at,
            usage_age_s: entry.age_s,
            last_good_usage: entry.last_good.as_ref(),
            last_error: entry.last_error.as_deref(),
            backoff_until: entry.backoff_until.filter(|_| entry.in_backoff(now)),
            ..self
        }
    }
}

/// Append the usage block shared by a `list` row and the `status` active row:
/// freshness alongside a served reading; else last-good and failure fields.
fn insert_usage_block(
    out: &mut Map<String, Value>,
    status: &str,
    has_usage: bool,
    row: &AccountRow<'_>,
    now: SystemTime,
) {
    if has_usage {
        out.extend(usage_freshness_fields(
            row.usage_fetched_at,
            row.usage_age_s,
        ));
    } else {
        out.extend(last_good_usage_fields(
            row.last_good_usage,
            row.usage_fetched_at,
            row.usage_age_s,
            now,
        ));
        out.extend(usage_failure_fields(
            status,
            row.last_error,
            row.backoff_until,
        ));
    }
}

/// A full account row for `list`.
pub fn account_row(row: &AccountRow<'_>, now: SystemTime) -> Map<String, Value> {
    let (status, usage) = usage_fields(row.usage_entry, row.usage_fetched_at, now);
    let has_usage = usage.is_some();
    let mut out = Map::new();
    out.insert("number".into(), row.number.into());
    out.insert("email".into(), row.email.into());
    out.insert("organizationName".into(), row.org_name.into());
    out.insert("organizationUuid".into(), row.org_uuid.into());
    out.insert("isOrganization".into(), (!row.org_uuid.is_empty()).into());
    out.insert("active".into(), row.active.into());
    out.insert("usageStatus".into(), status.into());
    out.insert("usage".into(), usage.map_or(Value::Null, Value::Object));
    if !row.alias.is_empty() {
        out.insert("alias".into(), row.alias.into());
    }
    // Present only when the slot is held out of rotation.
    if row.disabled {
        out.insert("disabled".into(), true.into());
    }
    // Present only when the slot is a fallback account.
    if row.fallback {
        out.insert("fallback".into(), true.into());
    }
    // A slot on the global default emits no policy key, so a fleet that never
    // sets a policy produces rows identical to those without the feature.
    if let Some(threshold) = row.policy.threshold {
        out.insert("threshold".into(), num(threshold));
    }
    // Lets a script warn ahead of the `relogin_required` that follows.
    if let Some(expires) = row.login_expires_at.filter(|e| !e.is_empty()) {
        out.insert("loginExpiresAt".into(), expires.into());
    }
    // The slot's plan once one has been fetched.
    if let Some(plan) = row.subscription_plan.filter(|p| oauth::truthy(p)) {
        out.insert("plan".into(), subscription_plan_fields(plan).into());
    }
    insert_usage_block(&mut out, status, has_usage, row, now);
    out
}

/// `list --json` when no account is managed yet. JSON mode never prompts.
pub fn empty_list_payload() -> Value {
    json!({"schemaVersion": SCHEMA_VERSION, "activeAccountNumber": null, "accounts": []})
}

/// `list --json` from its rows ([`account_row`]) and the pass's warnings.
///
/// `activeAccountNumber` is the number of the (last) row marked active. The
/// warnings and the unclaimed credentials are additive keys, absent when
/// empty: they are never printed, since stdout must stay one object.
pub fn list_payload(
    rows: Vec<Map<String, Value>>,
    duplicate_warnings: &[String],
    lockstep_warnings: &[String],
    unclaimed_credentials: &[String],
) -> Value {
    let active = rows
        .iter()
        .rev()
        .find(|r| r.get("active") == Some(&Value::Bool(true)))
        .and_then(|r| r.get("number").cloned())
        .unwrap_or(Value::Null);
    let mut out = Map::new();
    out.insert("schemaVersion".into(), SCHEMA_VERSION.into());
    out.insert("activeAccountNumber".into(), active);
    out.insert(
        "accounts".into(),
        rows.into_iter()
            .map(Value::Object)
            .collect::<Vec<_>>()
            .into(),
    );
    if !duplicate_warnings.is_empty() {
        out.insert("duplicateAccountWarnings".into(), duplicate_warnings.into());
    }
    if !lockstep_warnings.is_empty() {
        out.insert("lockstepUsageWarnings".into(), lockstep_warnings.into());
    }
    if !unclaimed_credentials.is_empty() {
        let mut sorted = unclaimed_credentials.to_vec();
        sorted.sort();
        out.insert("unclaimedCredentials".into(), sorted.into());
    }
    Value::Object(out)
}

/// `status --json` with no active Claude account.
pub fn status_payload_no_active() -> Value {
    json!({"schemaVersion": SCHEMA_VERSION, "active": null})
}

/// `status --json` when the active account is not managed.
pub fn status_payload_unmanaged(email: &str) -> Value {
    json!({"schemaVersion": SCHEMA_VERSION, "active": {"email": email, "managed": false}})
}

/// The managed active account `status --json` reports.
#[derive(Debug, Clone)]
pub struct ManagedStatus<'a> {
    pub number: i64,
    pub email: &'a str,
    pub org_name: &'a str,
    pub org_uuid: &'a str,
    pub alias: &'a str,
    pub entry: &'a UsageEntry,
    pub total_managed_accounts: usize,
}

/// `status --json` for a managed active account. The same decision-grade rule
/// as `list`: stale beyond trust reports `unavailable`, not `ok` with old
/// numbers.
pub fn status_payload_managed(status: &ManagedStatus<'_>, now: SystemTime) -> Value {
    let row = AccountRow::default().with_entry(status.entry, epoch_secs(now));
    let (usage_status, usage) = usage_fields(row.usage_entry, row.usage_fetched_at, now);
    let has_usage = usage.is_some();
    let mut active = Map::new();
    active.insert("number".into(), status.number.into());
    active.insert("email".into(), status.email.into());
    active.insert("organizationName".into(), status.org_name.into());
    active.insert("organizationUuid".into(), status.org_uuid.into());
    active.insert(
        "isOrganization".into(),
        (!status.org_uuid.is_empty()).into(),
    );
    active.insert("managed".into(), true.into());
    active.insert("usageStatus".into(), usage_status.into());
    active.insert("usage".into(), usage.map_or(Value::Null, Value::Object));
    if !status.alias.is_empty() {
        active.insert("alias".into(), status.alias.into());
    }
    insert_usage_block(&mut active, usage_status, has_usage, &row, now);
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "active": active,
        "totalManagedAccounts": status.total_managed_accounts,
    })
}

/// `str(ref["number"])` as Python formats it into a message.
fn ref_number(r: &Value) -> String {
    pyjson::repr(r.get("number").unwrap_or(&Value::Null))
}

fn ref_email(r: &Value) -> String {
    match r.get("email") {
        Some(Value::String(s)) => s.clone(),
        other => pyjson::repr(other.unwrap_or(&Value::Null)),
    }
}

/// The result of a switch that ran ([`account_ref`]s for `from` and `to`).
///
/// `switched` is whether the live identity actually changed (`from != to`),
/// covering recorded/live drift in plain rotation as well as a switch onto
/// the already-active account. `warnings` are the caller's extra warnings
/// followed by the switch's own.
pub fn switch_result(
    from_ref: Value,
    to_ref: Value,
    strategy: &str,
    warnings: Vec<String>,
) -> Value {
    let switched = from_ref != to_ref;
    let (reason, verb) = if switched {
        ("switched", "Switched to")
    } else {
        ("already-active", "Already on")
    };
    let message = format!(
        "{verb} Account-{} ({})",
        ref_number(&to_ref),
        ref_email(&to_ref)
    );
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "switched": switched,
        "from": from_ref,
        "to": to_ref,
        "strategy": strategy,
        "reason": reason,
        "message": message,
        "warnings": warnings,
    })
}

/// A switch that did not happen (`switched: false`).
///
/// The user neither left nor arrived anywhere, so `from` and `to` are both
/// the current account: callers pass `to_ref` (where they stayed) and
/// `from_ref` defaults to it.
pub fn switch_noop(
    strategy: &str,
    reason: &str,
    message: &str,
    from_ref: Option<Value>,
    to_ref: Option<Value>,
    warnings: Vec<String>,
) -> Value {
    let to_ref = to_ref.unwrap_or(Value::Null);
    let from_ref = from_ref.unwrap_or_else(|| to_ref.clone());
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "switched": false,
        "from": from_ref,
        "to": to_ref,
        "strategy": strategy,
        "reason": reason,
        "message": message,
        "warnings": warnings,
    })
}

/// The payload of a handled error: `type` is the error's class name as the
/// Python version reports it (`SwitchError`, `ConfigError`, ...).
pub fn error_envelope(error_type: &str, message: &str) -> Value {
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "error": {"type": error_type, "message": message},
    })
}

#[cfg(test)]
mod tests;
