//! The switch history and the fallback usage report. Rust only: the Python
//! version keeps no per-switch record beyond its log.
//!
//! Every switch that lands ([`crate::switcher::Switcher::perform_switch`],
//! whatever started it) appends one [`SwitchRecord`] to
//! `<backup_root>/switch_history.jsonl`: when, from and to which slot, the
//! trigger (`manual` for `cswap switch` and the dashboards, the auto-switch
//! engine's own trigger otherwise), whether each side was a fallback account
//! at that moment, and for an engine move onto a fallback account the
//! primaries' state that forced it. The flags are recorded rather than looked
//! up later, so unmarking an account does not rewrite its past.
//!
//! The file is rewritten whole (read, append, keep the last
//! [`MAX_RECORDS`], publish atomically) under its own lock,
//! `.switch_history.lock`. That lock is a leaf: nothing else is taken while it
//! is held, and it is taken after the switch's own locks are released, so it
//! adds no edge to the lock order and no network call runs under it. A failed
//! append is logged and never fails the switch.
//!
//! [`compute`] turns the records into a [`FallbackReport`]: time on fallback
//! accounts today, over the last 7 days and since a reset (`cswap fallback
//! --report --reset`, kept in `fallback_report.json`), entries into fallback,
//! the last entry and the current stint. A stint starts at a switch onto a
//! fallback account from a primary (or from nothing) and ends at the next
//! switch onto a primary. A stint the history leaves open counts up to now
//! only while the active account is still a fallback one; otherwise it was
//! left outside cswap (a `/login` in Claude Code) at a time nothing recorded,
//! and it is not counted.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::fsutil::{WriteOptions, atomic_write_text};
use crate::json_output::{SCHEMA_VERSION, timestamp};
use crate::locking::{DEFAULT_TIMEOUT, FileLock};
use crate::settings::atomic_write_json;
use crate::{Env, Result};

/// The history file under the backup root.
pub const HISTORY_FILENAME: &str = "switch_history.jsonl";
/// The history's own (leaf) lock.
pub const LOCK_FILENAME: &str = ".switch_history.lock";
/// Where `cswap fallback --report --reset` keeps its reset instant.
pub const RESET_FILENAME: &str = "fallback_report.json";
/// Records kept. A busy auto-switch with the default 5-minute cooldown makes
/// at most 288 switches a day; a typical day makes a handful. 2,000 records
/// (about 300 KB) keep the 7-day window whole in every case and months of an
/// ordinary history for the since-reset total.
pub const MAX_RECORDS: usize = 2000;
/// The rolling window of the summary.
pub const WEEK_S: f64 = 7.0 * 86400.0;
/// The trigger recorded for a switch nobody else named.
pub const MANUAL_TRIGGER: &str = "manual";

/// One switch that landed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchRecord {
    /// Epoch seconds.
    pub ts: f64,
    /// The slot left; `None` when nothing managed was active.
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub from_email: Option<String>,
    pub to: String,
    #[serde(default)]
    pub to_email: String,
    pub trigger: String,
    #[serde(default)]
    pub from_fallback: bool,
    #[serde(default)]
    pub to_fallback: bool,
    /// Why the engine moved onto a fallback account: the primaries' binding
    /// windows against their lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub fn history_path(backup_root: &Path) -> PathBuf {
    backup_root.join(HISTORY_FILENAME)
}

fn reset_path(backup_root: &Path) -> PathBuf {
    backup_root.join(RESET_FILENAME)
}

fn parse_lines(text: &str) -> Vec<SwitchRecord> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<SwitchRecord>(l).ok())
        .filter(|r| r.ts.is_finite())
        .collect()
}

/// Every readable record, oldest first. A missing or unreadable file is an
/// empty history; a line that does not parse is skipped.
pub fn read(backup_root: &Path) -> Vec<SwitchRecord> {
    match std::fs::read_to_string(history_path(backup_root)) {
        Ok(text) => {
            let mut records = parse_lines(&text);
            records.sort_by(|a, b| a.ts.total_cmp(&b.ts));
            records
        }
        Err(_) => Vec::new(),
    }
}

/// Append `record`, keeping the last [`MAX_RECORDS`]. Takes the history's
/// leaf lock; the caller must hold no other lock.
pub fn append(env: &Env, backup_root: &Path, record: &SwitchRecord) -> Result<()> {
    let _lock = FileLock::hold(env, &backup_root.join(LOCK_FILENAME), DEFAULT_TIMEOUT)?;
    let path = history_path(backup_root);
    let mut records = match std::fs::read_to_string(&path) {
        Ok(text) => parse_lines(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    records.push(record.clone());
    let skip = records.len().saturating_sub(MAX_RECORDS);
    let mut text = String::new();
    for r in &records[skip..] {
        text.push_str(&serde_json::to_string(r).map_err(std::io::Error::other)?);
        text.push('\n');
    }
    atomic_write_text(env, &path, &text, WriteOptions::default())
}

/// The reset instant `cswap fallback --report --reset` recorded, if any.
pub fn reset_at(backup_root: &Path) -> Option<f64> {
    let text = std::fs::read_to_string(reset_path(backup_root)).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .get("resetAt")
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
}

/// Record `now` as the start of the since-reset totals.
pub fn reset(env: &Env, backup_root: &Path, now: f64) -> Result<()> {
    let mut data = Map::new();
    data.insert("schemaVersion".into(), json!(SCHEMA_VERSION));
    data.insert("resetAt".into(), json!(now));
    atomic_write_json(env, &reset_path(backup_root), &data)
}

/// What [`compute`] reads.
#[derive(Debug, Clone, Copy)]
pub struct ReportInput<'a> {
    /// Oldest first.
    pub records: &'a [SwitchRecord],
    pub now: f64,
    /// Local midnight of today, epoch seconds.
    pub day_start: f64,
    /// The active managed slot when it is a fallback account.
    pub active_fallback: Option<&'a str>,
    pub reset_at: Option<f64>,
}

/// Time on fallback accounts, and the entries into them.
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackReport {
    /// The active account is a fallback one.
    pub active: bool,
    pub active_account: Option<String>,
    /// When the current stint began; `None` when not on fallback, or when
    /// the history does not show the entry.
    pub since: Option<f64>,
    pub today_seconds: f64,
    pub last7d_seconds: f64,
    pub entries7d: usize,
    pub reset_at: Option<f64>,
    /// Since [`FallbackReport::reset_at`], or over the whole history.
    pub since_reset_seconds: f64,
    pub entries_since_reset: usize,
    /// The most recent switch onto a fallback account from a primary.
    pub last_entry: Option<SwitchRecord>,
}

impl FallbackReport {
    /// The current stint's length, when its start is known.
    pub fn current_stint_seconds(&self, now: f64) -> Option<f64> {
        self.since.map(|s| (now - s).max(0.0))
    }
}

fn overlap(start: f64, end: f64, lo: f64, hi: f64) -> f64 {
    (end.min(hi) - start.max(lo)).max(0.0)
}

/// The report over `input`'s records (see the module doc for the stint rule).
pub fn compute(input: ReportInput<'_>) -> FallbackReport {
    let now = input.now;
    let mut stints: Vec<(f64, f64)> = Vec::new();
    let mut entries: Vec<&SwitchRecord> = Vec::new();
    let mut open: Option<f64> = None;
    for r in input.records {
        if r.ts > now {
            continue;
        }
        match (open, r.to_fallback) {
            (None, true) => {
                open = Some(r.ts);
                entries.push(r);
            }
            (Some(start), false) => {
                stints.push((start, r.ts));
                open = None;
            }
            _ => {}
        }
    }
    let active = input.active_fallback.is_some();
    let since = if active { open } else { None };
    if let Some(start) = since {
        stints.push((start, now));
    }
    let week_lo = now - WEEK_S;
    let reset_lo = input.reset_at.unwrap_or(f64::NEG_INFINITY);
    let total = |lo: f64| -> f64 { stints.iter().map(|&(s, e)| overlap(s, e, lo, now)).sum() };
    let count = |lo: f64| entries.iter().filter(|r| r.ts >= lo).count();
    FallbackReport {
        active,
        active_account: input.active_fallback.map(str::to_owned),
        since,
        today_seconds: total(input.day_start),
        last7d_seconds: total(week_lo),
        entries7d: count(week_lo),
        reset_at: input.reset_at,
        since_reset_seconds: total(reset_lo),
        entries_since_reset: count(reset_lo),
        last_entry: entries.last().map(|r| (*r).clone()),
    }
}

fn ts_or_null(epoch: Option<f64>) -> Value {
    epoch.and_then(timestamp).map_or(Value::Null, Value::String)
}

fn secs(f: f64) -> Value {
    json!(f.round() as i64)
}

/// The additive `fallback` object of `status --json` and `list --json`.
pub fn summary_json(report: &FallbackReport) -> Value {
    json!({
        "active": report.active,
        "since": ts_or_null(report.since),
        "last7dSeconds": secs(report.last7d_seconds),
        "entries7d": report.entries7d,
    })
}

fn slot_number(slot: &str) -> Value {
    slot.parse::<i64>().map_or(Value::Null, Value::from)
}

/// `cswap fallback --report --json`.
pub fn report_json(report: &FallbackReport, now: f64, fallback_accounts: &[String]) -> Value {
    let last_entry = report.last_entry.as_ref().map_or(Value::Null, |r| {
        json!({
            "at": ts_or_null(Some(r.ts)),
            "from": r.from.as_deref().map_or(Value::Null, slot_number),
            "to": slot_number(&r.to),
            "toEmail": r.to_email,
            "trigger": r.trigger,
            "detail": r.detail,
        })
    });
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "active": report.active,
        "activeAccountNumber": report.active_account.as_deref().map_or(Value::Null, slot_number),
        "since": ts_or_null(report.since),
        "currentStintSeconds": report.current_stint_seconds(now).map_or(Value::Null, secs),
        "todaySeconds": secs(report.today_seconds),
        "last7dSeconds": secs(report.last7d_seconds),
        "entries7d": report.entries7d,
        "resetAt": ts_or_null(report.reset_at),
        "sinceResetSeconds": secs(report.since_reset_seconds),
        "entriesSinceReset": report.entries_since_reset,
        "lastEntry": last_entry,
        "fallbackAccounts": fallback_accounts.iter().map(|n| slot_number(n)).collect::<Vec<_>>(),
    })
}

/// Local midnight of the day holding `now`, epoch seconds. A midnight a DST
/// change skips starts the day at the first whole hour that exists.
pub fn local_day_start(now: f64) -> f64 {
    use chrono::{Local, TimeZone};
    let Some(utc) = chrono::DateTime::from_timestamp(now.floor() as i64, 0) else {
        return now;
    };
    let date = utc.with_timezone(&Local).date_naive();
    for hour in 0..4 {
        let Some(t) = date.and_hms_opt(hour, 0, 0) else {
            continue;
        };
        match Local.from_local_datetime(&t) {
            chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
                return t.timestamp() as f64;
            }
            chrono::LocalResult::None => {}
        }
    }
    now
}

#[cfg(test)]
mod tests;
