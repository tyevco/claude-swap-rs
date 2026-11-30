//! Data models shared across cswap: accounts, per-account policy, the
//! snapshot rows interactive views read. Ports `models.py`.
//!
//! A leaf module: it must not depend on `settings`. The threshold bounds are
//! therefore declared here as literals and cross-checked against the
//! `autoswitch.threshold` spec in the tests.
//!
//! The platform enum is [`crate::env::Platform`], re-exported here.

use std::hash::{Hash, Hasher};
use std::path::PathBuf;

use serde_json::{Map, Value};

pub use crate::env::Platform;
use crate::usage_store::UsageEntry;
use crate::{Env, oauth, pyjson};

/// A value a validator refused, with the message the user sees (Python's
/// `ValueError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ValueError(pub String);

/// Lowercase and validate a proposed alias.
///
/// Shared by `cswap alias`, `cswap add --alias` and import validation so
/// every path enforces identical rules: letters, digits, `-`, `_` and `.`;
/// not purely digits (an alias can never collide with a slot number); not
/// leading with `-` (an argument parser would read it as an option, making
/// the alias impossible to pass back into any command once set).
pub fn normalize_alias(name: &str) -> Result<String, ValueError> {
    let normalized = name.trim().to_lowercase();
    if normalized.is_empty() {
        return Err(ValueError("alias cannot be empty".into()));
    }
    if normalized.chars().all(char::is_numeric) {
        return Err(ValueError(format!(
            "alias '{name}' cannot be purely numeric (reserved for slot numbers)"
        )));
    }
    if normalized.starts_with('-') {
        return Err(ValueError(format!(
            "alias '{name}' cannot start with '-' (would be read as a command flag)"
        )));
    }
    let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c);
    if !normalized.chars().all(valid) {
        return Err(ValueError(format!(
            "alias '{name}' may only contain letters, digits, '-', '_', and '.'"
        )));
    }
    Ok(normalized)
}

/// Per-account switch-away threshold bounds, in binding-window utilization
/// percent. Mirrors the `autoswitch.threshold` setting spec; the two are
/// asserted equal in this module's tests so they cannot drift apart.
pub const ACCOUNT_THRESHOLD_MIN: f64 = 40.0;
pub const ACCOUNT_THRESHOLD_MAX: f64 = 99.9;

/// Validate a per-account switch-away threshold.
///
/// Strict, unlike the forgiving clamp applied when *reading* a record: a user
/// who types 150 learns about it at set time rather than by watching the
/// account never switch away. This is the single write-boundary validator for
/// the value: the CLI verb, the store setter and any UI route through it.
///
/// Accepts a JSON number or a numeric string (the CLI hands over argv
/// strings). Rejects a boolean explicitly, and NaN and infinity by name. The
/// message always names the range.
pub fn normalize_account_threshold(value: &Value) -> Result<f64, ValueError> {
    let range_text = format!(
        "must be between {} and {}",
        pyjson::format_g(ACCOUNT_THRESHOLD_MIN),
        pyjson::format_g(ACCOUNT_THRESHOLD_MAX)
    );
    let refuse = || {
        ValueError(format!(
            "threshold {range_text}, got {}",
            pyjson::repr(value)
        ))
    };
    let pct = match value {
        Value::Number(n) => n.as_f64().ok_or_else(refuse)?,
        Value::String(s) => oauth::py_float_str(s).ok_or_else(refuse)?,
        _ => return Err(refuse()),
    };
    if !pct.is_finite() {
        return Err(refuse());
    }
    if !(ACCOUNT_THRESHOLD_MIN..=ACCOUNT_THRESHOLD_MAX).contains(&pct) {
        return Err(ValueError(format!(
            "threshold {range_text}, got {}",
            pyjson::format_g(pct)
        )));
    }
    Ok(pct)
}

pub const ACCOUNT_PRIORITY_MAX: i64 = 1000;

/// Validate a priority tier. Higher numbers are preferred; zero is default.
///
/// Accepts a JSON integer or a string of ASCII decimal digits. A float (even
/// `5.0`) and a boolean are refused, as Python refuses anything but an `int`.
pub fn normalize_account_priority(value: &Value) -> Result<i64, ValueError> {
    let refuse = || {
        ValueError(format!(
            "priority must be an integer between 0 and {ACCOUNT_PRIORITY_MAX}"
        ))
    };
    let n = match value {
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(refuse());
            }
            // Never convert an arbitrarily long hand-edited integer.
            let digits = s.trim_start_matches('0');
            if digits.len() > ACCOUNT_PRIORITY_MAX.to_string().len() {
                return Err(refuse());
            }
            if digits.is_empty() {
                0
            } else {
                digits.parse::<i64>().map_err(|_| refuse())?
            }
        }
        Value::Number(n) if !n.is_f64() => n.as_i64().ok_or_else(refuse)?,
        _ => return Err(refuse()),
    };
    if !(0..=ACCOUNT_PRIORITY_MAX).contains(&n) {
        return Err(refuse());
    }
    Ok(n)
}

/// Per-account auto-switch overrides, stored in the sequence record.
///
/// Defaults preserve existing behaviour. `priority` is read only by the opt-in
/// `priority-consume-first` strategy. `threshold` is this account's own
/// switch-away line in binding-window utilization percent; `None` inherits
/// `autoswitch.threshold`, so reserving headroom on one shared account does
/// not tax the whole fleet with a global line set to the strictest member's.
///
/// Value equality (and hashing) is what makes the omit-when-default record
/// convention testable. A stored threshold is never NaN: it passed
/// [`normalize_account_threshold`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AccountPolicy {
    pub threshold: Option<f64>,
    pub priority: i64,
}

impl Eq for AccountPolicy {}

impl Hash for AccountPolicy {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.threshold.map(f64::to_bits).hash(state);
        self.priority.hash(state);
    }
}

/// Information about a managed account, as stored in the sequence record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccountInfo {
    pub email: String,
    pub uuid: String,
    pub organization_uuid: String,
    pub organization_name: String,
    pub added: String,
    pub number: i64,
}

impl AccountInfo {
    /// Whether this is an organization account.
    pub fn is_organization(&self) -> bool {
        !self.organization_uuid.is_empty()
    }

    /// `email [OrgName]` or `email [personal]`.
    pub fn display_label(&self) -> String {
        let tag = if self.organization_name.is_empty() {
            "personal"
        } else {
            &self.organization_name
        };
        format!("{} [{tag}]", self.email)
    }

    /// From a sequence record's account entry. Missing or non-string fields
    /// read as empty.
    pub fn from_dict(number: i64, data: &Map<String, Value>) -> Self {
        let text = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        AccountInfo {
            email: text("email"),
            uuid: text("uuid"),
            organization_uuid: text("organizationUuid"),
            organization_name: text("organizationName"),
            added: text("added"),
            number,
        }
    }

    /// The record entry, keys in the order Python writes them.
    pub fn to_dict(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("email".into(), self.email.clone().into());
        out.insert("uuid".into(), self.uuid.clone().into());
        out.insert(
            "organizationUuid".into(),
            self.organization_uuid.clone().into(),
        );
        out.insert(
            "organizationName".into(),
            self.organization_name.clone().into(),
        );
        out.insert("added".into(), self.added.clone().into());
        out
    }
}

/// Whether a per-account listing draws `email`'s org tag under `ui.orgTag`.
///
/// `on` always, `off` never, `auto` only when another managed account
/// (`emails` lists every one, `email` included) has the same email.
pub fn org_tag_shown<S: AsRef<str>>(mode: &str, email: &str, emails: &[S]) -> bool {
    mode == "on" || (mode == "auto" && emails.iter().filter(|e| e.as_ref() == email).count() > 1)
}

/// One managed account as interactive views see it.
///
/// `usage` is the store-backed read model: display code reads
/// `usage.last_good`/`age_s` directly (it may show old data, annotated with
/// its age), while `usage.sentinel` carries derived states ("api key",
/// "token expired", ...) that replace the bars entirely.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccountSnapshot {
    pub number: String,
    pub email: String,
    pub org_name: String,
    pub org_uuid: String,
    pub is_active: bool,
    /// `"oauth"` or `"api_key"`.
    pub kind: String,
    pub switchable: bool,
    pub usage: UsageEntry,
    pub alias: String,
    /// Held out of auto-rotation (still a valid explicit target).
    pub disabled: bool,
    /// A fallback account: auto-switch moves to it only when no other account
    /// has headroom.
    pub fallback: bool,
    /// Per-account auto-switch overrides.
    pub policy: AccountPolicy,
    /// Stored subscription plan record (`subscription::PlanStore` shape), or
    /// `None` for a slot whose plan has never been fetched.
    pub subscription_plan: Option<Value>,
    /// The stored refresh token's expiry (epoch seconds), or `None` when
    /// missing or unreadable; see `oauth::login_expires_at_epoch`. Feeds the
    /// "re-login in 5d 12h" note every account view shows while it is due.
    pub login_expires_at: Option<f64>,
}

impl AccountSnapshot {
    /// Org tag for display: the org name, or `personal`.
    pub fn display_tag(&self) -> &str {
        if self.org_name.is_empty() {
            "personal"
        } else {
            &self.org_name
        }
    }
}

/// A coherent one-pass view of every managed account: metadata, active
/// detection and usage entries all come from the same collect pass, so a
/// consumer never sees an account list and usage table that disagree.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccountsSnapshot {
    pub active_number: Option<String>,
    pub accounts: Vec<AccountSnapshot>,
    pub taken_at: f64,
}

/// A switch in progress that can be rolled back: the originals it replaced
/// and the steps completed so far.
///
/// Rolling back needs the switcher (it rewrites the live credential and the
/// sequence record), so it lives there (`Switcher::rollback_switch`); this
/// holds the state and the order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchTransaction {
    pub original_credentials: String,
    pub original_config: String,
    pub original_account_num: String,
    pub original_email: String,
    pub config_path: PathBuf,
    pub completed_steps: Vec<String>,
}

impl SwitchTransaction {
    pub fn record_step(&mut self, step: &str) {
        self.completed_steps.push(step.to_owned());
    }

    /// The completed steps in the order a rollback undoes them: newest first.
    pub fn rollback_order(&self) -> impl Iterator<Item = &str> {
        self.completed_steps.iter().rev().map(String::as_str)
    }
}

/// The current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn get_timestamp(env: &Env) -> String {
    let now: chrono::DateTime<chrono::Utc> = env.clock.now().into();
    now.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    fn snapshot() -> AccountSnapshot {
        AccountSnapshot {
            number: "1".into(),
            email: "account-1@example.test".into(),
            org_name: "Example Org".into(),
            org_uuid: "00000000-0000-4000-8000-000000000001".into(),
            is_active: true,
            kind: "oauth".into(),
            switchable: true,
            usage: UsageEntry::default(),
            ..Default::default()
        }
    }

    // ---- normalize_account_threshold ----

    #[test]
    fn threshold_accepts_numbers_and_numeric_strings_in_range() {
        for (raw, want) in [
            (json!(40), 40.0),
            (json!(50), 50.0),
            (json!(99), 99.0),
            (json!(85), 85.0),
            (json!(85.5), 85.5),
            (json!(50.0), 50.0),
            (json!(99.9), 99.9),
            (json!("85"), 85.0),
            (json!("85.5"), 85.5),
            (json!("  85.5  "), 85.5),
            (json!("40"), 40.0),
            (json!("50"), 50.0),
            (json!("99.9"), 99.9),
        ] {
            assert_eq!(normalize_account_threshold(&raw), Ok(want), "{raw}");
        }
    }

    #[test]
    fn threshold_rejects_out_of_range() {
        for raw in [
            json!(20),
            json!(39.9),
            json!(100),
            json!(99.91),
            json!(0),
            json!(-85),
            json!(1000),
        ] {
            assert!(normalize_account_threshold(&raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn threshold_rejects_non_numeric() {
        for raw in [
            json!("abc"),
            json!(""),
            json!("  "),
            json!("85%"),
            json!("eighty-five"),
            Value::Null,
            json!([]),
            json!({}),
            json!(true),
        ] {
            assert!(normalize_account_threshold(&raw).is_err(), "{raw}");
        }
    }

    /// NaN fails every comparison and infinity passes the lower bound; both
    /// must be refused by name. (A JSON value cannot hold a NaN or infinite
    /// number, so only the string forms reach here.)
    #[test]
    fn threshold_rejects_nan_and_infinity() {
        for raw in ["nan", "inf", "-inf", "infinity", "NaN"] {
            assert!(normalize_account_threshold(&json!(raw)).is_err(), "{raw}");
        }
    }

    /// What `cswap threshold 2 20` prints.
    #[test]
    fn threshold_error_names_the_valid_range() {
        for raw in [
            json!(20),
            json!(100),
            json!("abc"),
            json!("nan"),
            json!("inf"),
        ] {
            let msg = normalize_account_threshold(&raw).unwrap_err().0;
            assert!(msg.contains("40"), "{msg}");
            assert!(msg.contains("99.9"), "{msg}");
        }
        assert_eq!(
            normalize_account_threshold(&json!(20)).unwrap_err().0,
            "threshold must be between 40 and 99.9, got 20"
        );
        assert_eq!(
            normalize_account_threshold(&json!("abc")).unwrap_err().0,
            "threshold must be between 40 and 99.9, got 'abc'"
        );
        assert_eq!(
            normalize_account_threshold(&json!(true)).unwrap_err().0,
            "threshold must be between 40 and 99.9, got True"
        );
    }

    #[test]
    fn threshold_boundaries_are_inclusive() {
        assert_eq!(
            normalize_account_threshold(&json!(ACCOUNT_THRESHOLD_MIN)),
            Ok(ACCOUNT_THRESHOLD_MIN)
        );
        assert_eq!(
            normalize_account_threshold(&json!(ACCOUNT_THRESHOLD_MAX)),
            Ok(ACCOUNT_THRESHOLD_MAX)
        );
    }

    // ---- bounds vs. the settings spec ----

    #[test]
    fn threshold_constants_have_the_documented_values() {
        assert_eq!(ACCOUNT_THRESHOLD_MIN, 40.0);
        assert_eq!(ACCOUNT_THRESHOLD_MAX, 99.9);
    }

    /// A per-account threshold settable outside the range the global setting
    /// accepts would be a second, silently different validity rule.
    #[test]
    fn threshold_constants_equal_the_global_threshold_spec_bounds() {
        let spec = crate::settings::setting_spec("autoswitch.threshold").unwrap();
        assert_eq!(Some(ACCOUNT_THRESHOLD_MIN), spec.lo);
        assert_eq!(Some(ACCOUNT_THRESHOLD_MAX), spec.hi);
    }

    // ---- normalize_account_priority ----

    #[test]
    fn priority_accepts_integers_and_digit_strings() {
        for (raw, want) in [
            (json!(0), 0),
            (json!(1000), 1000),
            (json!("7"), 7),
            (json!(" 0042 "), 42),
            (json!("0000000000000000000005"), 5),
            (json!("000"), 0),
        ] {
            assert_eq!(normalize_account_priority(&raw), Ok(want), "{raw}");
        }
    }

    #[test]
    fn priority_rejects_everything_else() {
        for raw in [
            json!(-1),
            json!(1001),
            json!(5.0),
            json!(true),
            json!(""),
            json!("-1"),
            json!("1e3"),
            json!("10000"),
            json!("99999999999999999999999"),
            json!("٣"),
            Value::Null,
        ] {
            assert_eq!(
                normalize_account_priority(&raw),
                Err(ValueError(
                    "priority must be an integer between 0 and 1000".into()
                )),
                "{raw}"
            );
        }
    }

    // ---- normalize_alias ----

    #[test]
    fn alias_is_lowercased_and_trimmed() {
        assert_eq!(normalize_alias("  Dev.Box_1 ").unwrap(), "dev.box_1");
    }

    #[test]
    fn alias_refusals_name_the_rule() {
        assert_eq!(
            normalize_alias("  ").unwrap_err().0,
            "alias cannot be empty"
        );
        assert!(
            normalize_alias("42")
                .unwrap_err()
                .0
                .contains("purely numeric")
        );
        assert!(
            normalize_alias("-x")
                .unwrap_err()
                .0
                .contains("start with '-'")
        );
        assert_eq!(
            normalize_alias("a b").unwrap_err().0,
            "alias 'a b' may only contain letters, digits, '-', '_', and '.'"
        );
        assert!(normalize_alias("café").is_err());
    }

    // ---- AccountPolicy ----

    #[test]
    fn policy_default_is_empty() {
        let p = AccountPolicy::default();
        assert_eq!(p.threshold, None);
        assert_eq!(p.priority, 0);
    }

    #[test]
    fn policies_compare_by_value() {
        assert_eq!(AccountPolicy::default(), AccountPolicy::default());
        let at = |t| AccountPolicy {
            threshold: Some(t),
            ..Default::default()
        };
        assert_eq!(at(85.0), at(85.0));
        assert_ne!(at(85.0), at(90.0));
    }

    #[test]
    fn policy_is_hashable() {
        let set: HashSet<AccountPolicy> = [AccountPolicy::default(), AccountPolicy::default()]
            .into_iter()
            .collect();
        assert_eq!(set.len(), 1);
    }

    // ---- AccountSnapshot ----

    #[test]
    fn snapshot_without_policy_yields_the_default() {
        let s = snapshot();
        assert_eq!(s.policy, AccountPolicy::default());
        assert!(!s.disabled);
        assert!(!s.fallback);
    }

    #[test]
    fn snapshot_policy_can_be_supplied() {
        let policy = AccountPolicy {
            threshold: Some(85.0),
            ..Default::default()
        };
        let s = AccountSnapshot {
            policy,
            ..snapshot()
        };
        assert_eq!(s.policy, policy);
        assert_eq!(s.display_tag(), "Example Org");
        let personal = AccountSnapshot {
            org_name: String::new(),
            ..snapshot()
        };
        assert_eq!(personal.display_tag(), "personal");
    }

    // ---- AccountInfo, org tags, transactions, timestamps ----

    #[test]
    fn account_info_round_trips_its_record() {
        let data = json!({
            "email": "a@x.com", "uuid": "u", "organizationUuid": null,
            "organizationName": "Org", "added": "2024-01-01T00:00:00Z",
        });
        let info = AccountInfo::from_dict(3, data.as_object().unwrap());
        assert_eq!(info.organization_uuid, "");
        assert!(!info.is_organization());
        assert_eq!(info.display_label(), "a@x.com [Org]");
        assert_eq!(
            pyjson::dumps(&Value::Object(info.to_dict())),
            r#"{"email": "a@x.com", "uuid": "u", "organizationUuid": "", "organizationName": "Org", "added": "2024-01-01T00:00:00Z"}"#
        );
        let personal = AccountInfo {
            organization_name: String::new(),
            ..info
        };
        assert_eq!(personal.display_label(), "a@x.com [personal]");
    }

    #[test]
    fn org_tag_modes() {
        let emails = ["a@x.com", "a@x.com", "b@x.com"];
        assert!(org_tag_shown("on", "b@x.com", &emails));
        assert!(!org_tag_shown("off", "a@x.com", &emails));
        assert!(org_tag_shown("auto", "a@x.com", &emails));
        assert!(!org_tag_shown("auto", "b@x.com", &emails));
    }

    #[test]
    fn transaction_rolls_back_newest_first() {
        let mut t = SwitchTransaction {
            original_credentials: String::new(),
            original_config: String::new(),
            original_account_num: "1".into(),
            original_email: "a@x.com".into(),
            config_path: PathBuf::from("/x"),
            completed_steps: Vec::new(),
        };
        t.record_step("credentials_written");
        t.record_step("config_written");
        assert_eq!(
            t.rollback_order().collect::<Vec<_>>(),
            ["config_written", "credentials_written"]
        );
    }

    #[test]
    fn timestamp_is_utc_seconds_with_z() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        // FakeClock starts at 2026-01-01T00:00:00Z.
        assert_eq!(get_timestamp(&env), "2026-01-01T00:00:00Z");
    }
}
