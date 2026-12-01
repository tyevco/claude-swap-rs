//! Demo data for screenshots and documentation (the `demo` feature).
//!
//! A demo build runs against a sandboxed [`Env`] ([`env`]): a temporary home,
//! the in-memory Keychain, loopback-only network and writes refused outside
//! the temporary root. [`seed`] fills it with four fictional accounts and
//! [`refresh_readings`] hands the usage store canned readings, held so no
//! collector tries the (refused) network while they are fresh:
//!
//! | Slot | Account | Plan | State | 5h / 7d |
//! |---|---|---|---|---|
//! | 1 | `alice@example.com` | Team | active | 96% / 58%, over the default 90% line |
//! | 2 | `bob@example.com` | Team | | 95% / 71%, over the line |
//! | 3 | `corp@example.com` | Enterprise | fallback | 8% / 22% |
//! | 4 | `dana@example.com` | Pro | disabled | 15% / 35% |
//!
//! With every primary account over its line, the fallback account is the
//! auto-switch target, so the demo shows the fallback logic at work.
//!
//! Never part of a release build: the feature refuses to compile without
//! debug assertions.

#[cfg(not(debug_assertions))]
compile_error!("the `demo` feature is for debug builds only (screenshots and docs)");

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};

use crate::clock::SystemClock;
use crate::fsutil::{self, WriteOptions};
use crate::oauth;
use crate::paths;
use crate::subscription;
use crate::switcher::Switcher;
use crate::usage_store::Identities;
use crate::{Env, Error, Platform, Result, pyjson};

/// One fictional account.
struct DemoAccount {
    num: &'static str,
    email: &'static str,
    alias: &'static str,
    org_uuid: &'static str,
    org_name: &'static str,
    /// The profile's `organization_type`, which names the plan.
    org_type: &'static str,
    tier: &'static str,
    five_hour: f64,
    seven_day: f64,
    fable: Option<f64>,
}

const ACCOUNTS: &[DemoAccount] = &[
    DemoAccount {
        num: "1",
        email: "alice@example.com",
        alias: "alice",
        org_uuid: "00000000-0000-4000-8000-00000000a001",
        org_name: "Example Team",
        org_type: "claude_team",
        tier: "default_claude_max_5x",
        five_hour: 96.0,
        seven_day: 58.0,
        fable: Some(41.0),
    },
    DemoAccount {
        num: "2",
        email: "bob@example.com",
        alias: "bob",
        org_uuid: "00000000-0000-4000-8000-00000000a001",
        org_name: "Example Team",
        org_type: "claude_team",
        tier: "default_claude_max_5x",
        five_hour: 95.0,
        seven_day: 71.0,
        fable: Some(64.0),
    },
    DemoAccount {
        num: "3",
        email: "corp@example.com",
        alias: "corp",
        org_uuid: "00000000-0000-4000-8000-00000000c003",
        org_name: "Example Corp",
        org_type: "claude_enterprise",
        tier: "default_claude_max_20x",
        five_hour: 8.0,
        seven_day: 22.0,
        fable: None,
    },
    DemoAccount {
        num: "4",
        email: "dana@example.com",
        alias: "dana",
        org_uuid: "",
        org_name: "",
        org_type: "claude_pro",
        tier: "default_claude_ai",
        five_hour: 15.0,
        seven_day: 35.0,
        fable: None,
    },
];

/// The slot marked as a fallback account.
pub const FALLBACK_SLOT: &str = "3";
/// The slot held out of rotation.
pub const DISABLED_SLOT: &str = "4";
/// The slot that is signed in.
pub const ACTIVE_SLOT: &str = "1";

/// How long a reading is held before [`refresh_readings`] should run again.
/// The store caps a hold at an hour from the measurement.
pub const HOLD_S: f64 = 3600.0;

/// A sandboxed environment rooted at `root` for this platform, on the real
/// clock so countdowns move. See [`Env::sandbox`] for what it isolates.
pub fn env(root: &Path) -> Env {
    let platform = Platform::detect(&BTreeMap::new());
    let env = Env::sandbox(root, platform).with_clock(Arc::new(SystemClock));
    assert_isolated(&env);
    env
}

/// Panic unless `env` is a sandbox whose home is not the user's own. Every
/// demo entry point calls this before touching anything.
pub fn assert_isolated(env: &Env) {
    assert!(env.is_sandboxed(), "demo: refusing a non-sandboxed Env");
    assert_eq!(
        env.network,
        crate::NetworkPolicy::LoopbackOnly,
        "demo: refusing an Env with network access"
    );
    if let Some(real) = std::env::home_dir() {
        assert!(
            !env.home.starts_with(&real),
            "demo: refusing to run in the real home {}",
            real.display()
        );
    }
    assert!(
        env.check_write(&env.home.join(".claude.json")).is_ok()
            && env.check_write(Path::new("/")).is_err(),
        "demo: the sandbox write guard is not in place"
    );
}

fn epoch(t: SystemTime) -> f64 {
    oauth::epoch_secs(t)
}

fn iso(ts: f64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts as i64, 0)
        .unwrap_or_default()
        .to_rfc3339()
}

fn credentials(acc: &DemoAccount, now: f64) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": format!("demo-access-{}", acc.num),
        "refreshToken": format!("demo-refresh-{}", acc.num),
        // Thirty days out: no refresh is attempted while the demo runs.
        "expiresAt": ((now + 30.0 * 86400.0) * 1000.0) as i64,
        "scopes": ["user:inference", "user:profile"],
    }}))
}

fn oauth_account(acc: &DemoAccount) -> Value {
    json!({
        "emailAddress": acc.email,
        "accountUuid": format!("00000000-0000-4000-9000-00000000000{}", acc.num),
        "organizationUuid": acc.org_uuid,
        "organizationName": acc.org_name,
        "displayName": acc.alias,
    })
}

/// Fill the sandboxed store behind `sw` with the demo accounts, sign in the
/// active one and record their plans. Does nothing when a roster exists.
pub fn seed(sw: &Switcher) -> Result<()> {
    assert_isolated(&sw.env);
    if sw.get_sequence_data()?.is_some() {
        return Ok(());
    }
    sw.setup_directories()?;
    sw.init_sequence_file()?;
    let now = epoch(sw.env.clock.now());
    let mut data = sw
        .get_sequence_data()?
        .ok_or_else(|| Error::Demo("no roster after init".into()))?;
    let mut plans = Map::new();
    for acc in ACCOUNTS {
        let config = json!({"oauthAccount": oauth_account(acc)});
        sw.write_account_credentials(acc.num, acc.email, &credentials(acc, now))?;
        sw.write_account_config(acc.num, acc.email, &pyjson::dumps(&config))?;
        data["accounts"].as_object_mut().expect("accounts").insert(
            acc.num.into(),
            json!({
                "email": acc.email,
                "uuid": oauth_account(acc)["accountUuid"],
                "organizationUuid": acc.org_uuid,
                "organizationName": acc.org_name,
                "added": "2026-01-05T09:00:00Z",
            }),
        );
        data["sequence"]
            .as_array_mut()
            .expect("sequence")
            .push(json!(acc.num.parse::<i64>().unwrap_or_default()));
        plans.insert(
            subscription::identity_key(acc.email, Some(acc.org_uuid)),
            json!({
                "plan": {"tier": acc.tier, "organizationType": acc.org_type,
                         "subscriptionStatus": "active"},
                "fetchedAt": now,
            }),
        );
    }
    data.insert("activeAccountNumber".into(), json!(1));
    sw.write_json(&sw.sequence_file, &data)?;
    sw.subscription_store().save(&plans)?;

    let active = ACCOUNTS
        .iter()
        .find(|a| a.num == ACTIVE_SLOT)
        .expect("active slot");
    sw.store().write_credentials(&credentials(active, now))?;
    let global = paths::global_config_path(&sw.env);
    fsutil::atomic_write_text(
        &sw.env,
        &global,
        &pyjson::dumps_indent2(&json!({"oauthAccount": oauth_account(active)})),
        WriteOptions::default(),
    )?;

    for acc in ACCOUNTS {
        sw.set_alias(acc.num, acc.alias)?;
    }
    sw.set_account_fallback(FALLBACK_SLOT, true)?;
    sw.set_account_disabled(DISABLED_SLOT, true)?;
    refresh_readings(sw)
}

/// The usage API's answer for `acc` at `now`, normalised as a fetch would.
fn reading(acc: &DemoAccount, now: SystemTime) -> Result<Value> {
    let t = epoch(now);
    let mut api = json!({
        "five_hour": {"utilization": acc.five_hour, "resets_at": iso(t + 100.0 * 60.0)},
        "seven_day": {"utilization": acc.seven_day,
                      "resets_at": iso(t + 3.0 * 86400.0 + 5.0 * 3600.0)},
    });
    if let Some(pct) = acc.fable {
        api["limits"] = json!([{
            "kind": "weekly_scoped",
            "percent": pct,
            "resets_at": iso(t + 3.0 * 86400.0 + 5.0 * 3600.0),
            "scope": {"model": {"display_name": "Fable"}},
        }]);
    }
    oauth::build_usage_result(&api, now)
        .map_err(|e| Error::Demo(format!("reading: {e:?}")))?
        .ok_or_else(|| Error::Demo("empty reading".into()))
}

/// Hand the usage store a fresh canned reading for every demo account, held
/// for [`HOLD_S`] so no collector fetches meanwhile. Call it again before the
/// hold lapses to keep the demo's figures.
pub fn refresh_readings(sw: &Switcher) -> Result<()> {
    assert_isolated(&sw.env);
    let now = sw.env.clock.now();
    let mut readings = BTreeMap::new();
    let mut identities: Identities = BTreeMap::new();
    for acc in ACCOUNTS {
        readings.insert(acc.num.to_owned(), (reading(acc, now)?, 0.0));
        identities.insert(
            acc.num.to_owned(),
            (acc.email.to_owned(), acc.org_uuid.to_owned()),
        );
    }
    sw.usage_store()
        .adopt(&readings, &identities, Some(HOLD_S))?;
    Ok(())
}

/// How often a long-running demo should call [`refresh_readings`].
pub const REFRESH_EVERY: Duration = Duration::from_secs(600);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::Printer;
    use crate::switcher::Console;

    fn switcher(root: &Path) -> Switcher {
        let (console, _out, _err) = Console::captured(Printer::default());
        Switcher::new(env(root), console, false).unwrap()
    }

    #[test]
    fn seeds_four_accounts_inside_the_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let sw = switcher(tmp.path());
        seed(&sw).unwrap();
        assert!(sw.env.check_write(&sw.backup_dir).is_ok());
        let data = sw.get_sequence_data().unwrap().unwrap();
        assert_eq!(data["accounts"].as_object().unwrap().len(), 4);
        assert_eq!(sw.fallback_account_numbers().unwrap(), vec!["3"]);
        assert_eq!(sw.disabled_account_numbers().unwrap(), vec!["4"]);
        // Seeding again changes nothing.
        let before = std::fs::read(&sw.sequence_file).unwrap();
        seed(&sw).unwrap();
        assert_eq!(std::fs::read(&sw.sequence_file).unwrap(), before);
    }

    #[test]
    fn readings_are_held_and_decision_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let sw = switcher(tmp.path());
        seed(&sw).unwrap();
        let now = epoch(sw.env.clock.now());
        let identities: Identities = ACCOUNTS
            .iter()
            .map(|a| {
                (
                    a.num.to_owned(),
                    (a.email.to_owned(), a.org_uuid.to_owned()),
                )
            })
            .collect();
        let entries = sw.usage_store().entries(&identities, &[] as &[&str]);
        for acc in ACCOUNTS {
            let num = acc.num;
            let entry = &entries[num];
            assert!(entry.held(now), "slot {num} is held");
            assert!(entry.last_good.is_some());
        }
    }

    #[test]
    #[should_panic(expected = "non-sandboxed")]
    fn refuses_the_real_environment() {
        assert_isolated(&Env::from_process());
    }
}
