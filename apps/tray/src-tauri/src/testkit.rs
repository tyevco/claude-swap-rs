//! Snapshot fixtures for the tray's unit tests.

use chrono::{DateTime, Utc};
use cswap_core::models::{AccountSnapshot, AccountsSnapshot};
use cswap_core::usage_store::UsageEntry;
use serde_json::{Value, json};

/// `ts` as the usage API writes `resets_at`.
pub fn iso(ts: f64) -> String {
    DateTime::<Utc>::from_timestamp(ts as i64, 0)
        .expect("in range")
        .to_rfc3339()
}

/// A reading whose 5h window resets in 2 hours and 7d window in 3 days.
pub fn reading(five: f64, seven: f64, now: f64) -> Value {
    json!({
        "five_hour": {"pct": five, "resets_at": iso(now + 7200.0)},
        "seven_day": {"pct": seven, "resets_at": iso(now + 3.0 * 86400.0)},
    })
}

/// An OAuth account with `usage` as its last good reading, fetched at the
/// reading's own time (or never, for a null reading).
pub fn account(num: &str, email: &str, usage: Value) -> AccountSnapshot {
    let fetched = (!usage.is_null()).then_some(1_800_000_000.0);
    AccountSnapshot {
        number: num.into(),
        email: email.into(),
        kind: "oauth".into(),
        switchable: true,
        usage: UsageEntry {
            last_good: (!usage.is_null()).then_some(usage),
            fetched_at: fetched,
            ..UsageEntry::default()
        },
        ..AccountSnapshot::default()
    }
}

/// A snapshot whose active account is `active`.
pub fn snapshot(mut accounts: Vec<AccountSnapshot>, active: Option<&str>) -> AccountsSnapshot {
    for acc in &mut accounts {
        acc.is_active = Some(acc.number.as_str()) == active;
    }
    AccountsSnapshot {
        active_number: active.map(str::to_owned),
        accounts,
        taken_at: 1_800_000_000.0,
    }
}
