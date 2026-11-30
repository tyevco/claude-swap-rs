//! The usage collector. Ports `test_switcher.py`'s
//! `TestFetchAccountUsageSessionProfile`,
//! `TestFetchAccountUsageFromAnotherProfile`, `TestDeadTokenQuarantine`,
//! `TestStrikeUnbindsInCollector`, `TestHealedStrikeUnblocksFetching`,
//! `TestActiveSlotStrikeParity`, `TestActiveReloginRecovery`,
//! `TestAccountInfoOrgFields`, `TestActiveAccountRefresh`'s collector cases,
//! `test_api_key_accounts.py`'s `TestUsageDisplay` and
//! `test_backup_read_pacing.py`'s `TestStrikeBindingReadsFresh`. Python
//! patches `oauth.try_fetch_usage_for_account`; here
//! [`Harness::on_usage`] answers each request.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::clock::FakeClock;
use crate::credentials::ActiveCredentials;
use crate::json_output::{
    USAGE_API_KEY, USAGE_KEYCHAIN_UNAVAILABLE, USAGE_NO_CREDENTIALS, USAGE_RELOGIN_REQUIRED,
    USAGE_TOKEN_EXPIRED,
};
use crate::oauth::{self, Identity, UsageOutcome};
use crate::switcher::AccountInfoRow;
use crate::switcher::testkit::*;
use crate::usage_store::{FetchRecord, Identities, UsageEntry};
use crate::{Platform, pyjson};

const EMAIL: &str = "owner@example.com";
const UUID: &str = "owner-uuid";
const ORG: &str = "owner-org";

fn usage() -> Value {
    json!({"five_hour": {"pct": 25.0}, "seven_day": {"pct": 10.0}})
}

fn ok_usage() -> UsageOutcome {
    UsageOutcome {
        usage: Some(usage()),
        ..Default::default()
    }
}

fn row(num: i64, email: &str, active: bool, creds: &str) -> AccountInfoRow {
    AccountInfoRow {
        number: num,
        email: email.into(),
        is_active: active,
        credentials: creds.into(),
        ..Default::default()
    }
}

fn ids(num: &str, email: &str, org: &str) -> Identities {
    [(num.to_owned(), (email.to_owned(), org.to_owned()))].into()
}

/// Record an `invalid_grant` strike on `num`, bound to `creds`.
fn strike(h: &Harness, num: &str, email: &str, org: &str, creds: Option<&str>) {
    let id = ids(num, email, org);
    let claims =
        h.sw.usage_store()
            .reserve(&[num], &id, false, false, &[] as &[&str])
            .unwrap();
    let rec = FetchRecord {
        error: Some("invalid_grant".into()),
        struck_fp: creds.and_then(oauth::credential_fingerprint),
        ..Default::default()
    };
    h.sw.usage_store()
        .record(&[(num.to_owned(), rec)].into(), &id, Some(&claims), None)
        .unwrap();
}

fn collect(h: &Harness, fetch: Option<&BTreeSet<String>>) -> BTreeMap<String, UsageEntry> {
    let info = h.sw.build_accounts_info().unwrap();
    h.sw.collect_usage_entries(&info, fetch, false).unwrap()
}

// -- build_accounts_info ------------------------------------------------------

#[test]
fn account_info_detects_the_active_slot_by_email_and_org() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data_with_org());
    h.mock_org_claude_config();
    h.sw.write_account_credentials("2", "user@example.com", "personal-backup")
        .unwrap();
    h.active_reads(ActiveCredentials {
        value: Some("live-creds".into()),
        keychain_unavailable: false,
        degraded: false,
    });
    let info = h.sw.build_accounts_info().unwrap();
    assert_eq!(info.len(), 2);
    assert_eq!(info[0].number, 1);
    assert!(info[0].is_active);
    assert_eq!(info[0].org_name, "Acme Corp");
    assert_eq!(info[0].org_uuid, "org-uuid-5678");
    assert_eq!(info[0].credentials, "live-creds");
    assert!(!info[1].is_active);
    assert_eq!(info[1].org_uuid, "");
    assert_eq!(info[1].credentials, "personal-backup");
}

#[test]
fn account_info_records_the_active_reads_verdict() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    h.write_sequence(&{
        let mut d = sample_sequence_data();
        d["accounts"]["1"]["email"] = json!("test@example.com");
        d
    });
    h.mock_claude_config();
    h.active_reads(ActiveCredentials {
        value: Some(String::new()),
        keychain_unavailable: true,
        degraded: false,
    });
    let info = h.sw.build_accounts_info().unwrap();
    assert!(h.sw.active_keychain_unavailable());
    assert_eq!(
        h.sw.static_usage_sentinel(&info[0]),
        Some(USAGE_KEYCHAIN_UNAVAILABLE)
    );
    assert_eq!(
        h.sw.static_usage_sentinel(&info[1]),
        Some(USAGE_NO_CREDENTIALS)
    );
    h.sw.record_active_verdict(None);
}

#[test]
fn static_sentinels() {
    let h = Harness::new();
    h.init();
    assert_eq!(
        h.sw.static_usage_sentinel(&row(1, "a@x.com", false, "sk-ant-api03-key")),
        Some(USAGE_API_KEY)
    );
    assert_eq!(
        h.sw.static_usage_sentinel(&row(1, "a@x.com", false, "")),
        Some(USAGE_NO_CREDENTIALS)
    );
    // An expired active token is not static: the fetch path refreshes it.
    let expired = h.oauth_creds("sk", -3600.0);
    assert_eq!(
        h.sw.static_usage_sentinel(&row(1, "a@x.com", true, &expired)),
        None
    );
}

#[test]
fn an_unreadable_backup_reads_as_keychain_unavailable_not_absent() {
    let h = Harness::on(Platform::MacOs);
    h.init();
    h.sw.write_account_credentials("2", "b@x.com", "creds")
        .unwrap();
    h.keychain.lock(true);
    let r = row(2, "b@x.com", false, "");
    assert_eq!(
        h.sw.static_usage_sentinel(&r),
        Some(USAGE_KEYCHAIN_UNAVAILABLE)
    );
    h.keychain.lock(false);
}

// -- the S1 entry points ------------------------------------------------------

#[test]
fn snapshot_usage_by_account_and_plans_work_now() {
    let h = Harness::new();
    h.fleet(2);
    h.make_live("account-1@example.test", 1);
    h.on_profile(|_| None);
    let calls = h.usage_returns(ok_usage());
    let snap = h.sw.accounts_snapshot(None).unwrap();
    assert_eq!(snap.active_number.as_deref(), Some("1"));
    assert_eq!(snap.accounts.len(), 2);
    assert_eq!(snap.accounts[1].usage.last_good, Some(usage()));
    assert_eq!(calls.lock().unwrap().len(), 2);
    // Fresh rows are served from the store.
    let by = h.sw.usage_by_account().unwrap();
    assert_eq!(by["2"], Some(usage()));
    assert_eq!(calls.lock().unwrap().len(), 2);
    h.sw.refresh_subscription_plans().unwrap();
    assert!(h.sw.usage_entries_by_account(None, false).is_ok());
}

#[test]
fn api_key_slots_short_circuit_the_collector() {
    let h = Harness::new();
    h.init();
    h.sw.add_account_from_token("sk-ant-api03-k", None, None, false)
        .unwrap();
    let calls = h.usage_returns(ok_usage());
    let entries = collect(&h, None);
    assert_eq!(entries["1"].sentinel.as_deref(), Some(USAGE_API_KEY));
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn a_successful_fetch_commits_its_poll_plan() {
    let h = Harness::new();
    h.fleet(1);
    h.usage_returns(ok_usage());
    collect(&h, None);
    let e = &h
        .sw
        .usage_store()
        .entries::<&str>(&ids("1", "account-1@example.test", ""), &[])["1"];
    assert!(e.next_poll_at.is_some() && e.poll_interval_s.is_some());
    assert_eq!(e.last_good, Some(usage()));
}

#[test]
fn a_cache_only_pass_fetches_nothing() {
    let h = Harness::new();
    h.fleet(2);
    let calls = h.usage_returns(ok_usage());
    collect(&h, Some(&BTreeSet::new()));
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn workers_inherit_the_active_verdict() {
    let h = Harness::new();
    h.fleet(2);
    h.sw.record_active_verdict(Some(ActiveCredentials {
        value: Some(String::new()),
        keychain_unavailable: false,
        degraded: true,
    }));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    h.on_usage(move |sw, _| {
        s.lock().unwrap().push(sw.active_read_degraded());
        ok_usage()
    });
    let info = [
        row(1, "account-1@example.test", false, "{}"),
        row(2, "account-2@example.test", false, "{}"),
    ];
    let refs: Vec<&AccountInfoRow> = info.iter().collect();
    h.sw.run_usage_fetches(&refs, &BTreeMap::new(), &BTreeMap::new());
    assert_eq!(*seen.lock().unwrap(), vec![true, true]);
    h.sw.record_active_verdict(None);
}

#[test]
fn replan_new_active_pulls_the_plan_earlier_only() {
    let h = Harness::new();
    h.fleet(1);
    let id = ids("1", "account-1@example.test", "");
    h.usage_returns(ok_usage());
    collect(&h, None);
    let store = h.sw.usage_store();
    let far = 9_999_999_999.0;
    store
        .set_poll_plan(&[("1".into(), (Some(far), Some(600.0)))].into(), &id)
        .unwrap();
    h.sw.replan_new_active("1", "account-1@example.test", "");
    let e = &store.entries::<&str>(&id, &[])["1"];
    assert!(e.next_poll_at.unwrap() < far);
    assert_eq!(e.poll_interval_s, Some(crate::poll_policy::MIN_INTERVAL_S));
}

// -- quarantine ---------------------------------------------------------------

#[test]
fn collector_surfaces_relogin_sentinel_and_skips_fetch() {
    let h = Harness::new();
    h.fleet(2);
    let backup = h.sw.read_account_credentials("2", "account-2@example.test");
    strike(&h, "2", "account-2@example.test", "", Some(&backup));
    let calls = h.usage_returns(ok_usage());
    let entries = collect(&h, None);
    assert_eq!(
        entries["2"].sentinel.as_deref(),
        Some(USAGE_RELOGIN_REQUIRED)
    );
    assert!(calls.lock().unwrap().iter().all(|c| c.0 != "2"));
}

#[test]
fn relogin_surfaces_the_same_pass_on_invalid_grant() {
    let h = Harness::new();
    h.fleet(1);
    let backup = h.sw.read_account_credentials("1", "account-1@example.test");
    let fp = oauth::credential_fingerprint(&backup);
    h.usage_returns(UsageOutcome {
        error: Some("invalid_grant".into()),
        struck_fp: fp,
        ..Default::default()
    });
    let entries = collect(&h, None);
    assert_eq!(
        entries["1"].sentinel.as_deref(),
        Some(USAGE_RELOGIN_REQUIRED)
    );
}

#[test]
fn a_replaced_credential_lifts_the_strike_and_fetches_again() {
    let h = Harness::new();
    h.fleet(1);
    let old = h.sw.read_account_credentials("1", "account-1@example.test");
    strike(&h, "1", "account-1@example.test", "", Some(&old));
    h.sw.write_account_credentials(
        "1",
        "account-1@example.test",
        &h.oauth_creds("sk-relogged", 3600.0),
    )
    .unwrap();
    // Past the strike's backoff.
    let calls = h.usage_returns(ok_usage());
    let entries = collect(&h, None);
    assert_ne!(
        entries["1"].sentinel.as_deref(),
        Some(USAGE_RELOGIN_REQUIRED)
    );
    let row = &h
        .sw
        .usage_store()
        .entries::<&str>(&ids("1", "account-1@example.test", ""), &[])["1"];
    assert_eq!(row.auth_dead_strikes, 0);
    let _ = calls;
}

#[test]
fn a_stale_cached_fingerprint_cannot_heal_a_strike() {
    let h = Harness::new();
    h.fleet(1);
    let a = h.sw.read_account_credentials("1", "account-1@example.test");
    let b = h.oauth_creds("sk-b", 3600.0);
    h.sw.write_account_credentials("1", "account-1@example.test", &b)
        .unwrap();
    strike(&h, "1", "account-1@example.test", "", Some(&b));
    let entry =
        h.sw.usage_store()
            .entries::<&str>(&ids("1", "account-1@example.test", ""), &[]);
    // The caller's stored value is generation A (a stale cache): the fresh
    // backup read still holds the strike on B.
    assert!(h.sw.entry_token_dead(&entry["1"], "1", "account-1@example.test", &a, false));
}

#[test]
fn an_unreadable_backup_holds_the_strike() {
    let h = Harness::new();
    h.fleet(1);
    let a = h.sw.read_account_credentials("1", "account-1@example.test");
    strike(
        &h,
        "1",
        "account-1@example.test",
        "",
        Some("{\"claudeAiOauth\": {\"refreshToken\": \"rt-other\"}}"),
    );
    let entry =
        h.sw.usage_store()
            .entries::<&str>(&ids("1", "account-1@example.test", ""), &[]);
    h.inject(|f| match f {
        crate::switcher::Fault::ReadAccountCredentialsEx { .. } => Err(injected("locked")),
        _ => Ok(()),
    });
    assert!(h.sw.entry_token_dead(&entry["1"], "1", "account-1@example.test", &a, false));
    // ...and the slot-number form will not condemn what it cannot see.
    assert!(!h.sw.slot_token_dead("1", "account-1@example.test").unwrap());
    h.heal();
}

#[test]
fn active_strike_bound_to_backup_is_not_healed_by_the_live_fingerprint() {
    let h = Harness::new();
    h.fleet(1);
    h.make_live("account-1@example.test", 1);
    let backup = h.sw.read_account_credentials("1", "account-1@example.test");
    strike(&h, "1", "account-1@example.test", "", Some(&backup));
    let calls = h.usage_returns(ok_usage());
    let entries = collect(&h, None);
    assert_eq!(
        entries["1"].sentinel.as_deref(),
        Some(USAGE_RELOGIN_REQUIRED)
    );
    assert!(calls.lock().unwrap().is_empty());
    assert!(h.sw.slot_token_dead("1", "account-1@example.test").unwrap());
}

// -- relogin recovery (#456) --------------------------------------------------

struct Relogin {
    h: Harness,
    clock: Arc<FakeClock>,
    calls: Arc<Mutex<Vec<String>>>,
}

fn cred(h: &Harness, name: &str, expires_in_s: f64) -> String {
    let now = oauth::epoch_secs(h.env.clock.now());
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": format!("at-{name}"), "refreshToken": format!("rt-{name}"),
        "expiresAt": ((now + expires_in_s) * 1000.0) as i64}}))
}

/// `_quarantined`: slot 1 is the active account and `old` (live and backup)
/// was refused; past the strike's backoff.
fn quarantined(profile_ok: bool) -> Relogin {
    let clock = Arc::new(FakeClock::new());
    let c = clock.clone();
    let h = Harness::with_env(Platform::Linux, move |e| e.with_clock(c));
    std::fs::write(
        h.home.join(".claude.json"),
        pyjson::dumps(&json!({"oauthAccount": {
            "emailAddress": EMAIL, "accountUuid": UUID, "organizationUuid": ORG}})),
    )
    .unwrap();
    h.write_sequence(&json!({"activeAccountNumber": 1, "sequence": [1],
        "accounts": {"1": {"email": EMAIL, "uuid": UUID, "organizationUuid": ORG}}}));
    let old = cred(&h, "old", -3600.0);
    h.sw.write_account_credentials("1", EMAIL, &old).unwrap();
    std::fs::write(h.home.join(".claude").join(".credentials.json"), &old).unwrap();
    strike(&h, "1", EMAIL, ORG, Some(&old));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (u, p) = (calls.clone(), calls.clone());
    h.on_usage(move |_, call| {
        u.lock()
            .unwrap()
            .push(format!("usage:{}", call.credentials));
        ok_usage()
    });
    h.on_profile(move |token| {
        p.lock().unwrap().push(format!("profile:{token}"));
        profile_ok.then(|| Identity {
            uuid: UUID.into(),
            email: Some(EMAIL.into()),
            organization_uuid: Some(ORG.into()),
        })
    });
    h.refresh_returns(crate::oauth::RefreshOutcome::failed("invalid_grant"));
    clock.advance(Duration::from_secs(600));
    Relogin { h, clock, calls }
}

fn relogin(r: &Relogin, name: &str) -> String {
    let new = cred(&r.h, name, 3600.0);
    std::fs::write(r.h.home.join(".claude").join(".credentials.json"), &new).unwrap();
    new
}

#[test]
fn a_new_login_is_saved_then_fetched() {
    let r = quarantined(true);
    assert_eq!(
        collect(&r.h, None)["1"].sentinel.as_deref(),
        Some(USAGE_RELOGIN_REQUIRED)
    );
    assert!(r.calls.lock().unwrap().is_empty());

    let new = relogin(&r, "new");
    let entry = collect(&r.h, None).remove("1").unwrap();
    assert_eq!(entry.sentinel, None);
    assert_eq!(entry.last_good, Some(usage()));
    assert_eq!(r.h.sw.read_account_credentials("1", EMAIL), new);
    assert!(
        !r.h.sw
            .usage_store()
            .entries::<&str>(&ids("1", EMAIL, ORG), &[])["1"]
            .token_dead(None)
    );
    // Ownership is settled and the backup saved before the usage request.
    assert_eq!(
        *r.calls.lock().unwrap(),
        vec!["profile:at-new".to_owned(), format!("usage:{new}")]
    );
}

#[test]
fn an_unverified_login_is_not_fetched_and_the_retry_is_paced() {
    let r = quarantined(false);
    relogin(&r, "new");
    let entry = collect(&r.h, None).remove("1").unwrap();
    assert_eq!(entry.sentinel.as_deref(), Some(USAGE_RELOGIN_REQUIRED));
    assert_eq!(*r.calls.lock().unwrap(), vec!["profile:at-new".to_owned()]);
    let row =
        &r.h.sw
            .usage_store()
            .entries::<&str>(&ids("1", EMAIL, ORG), &[])["1"];
    assert_eq!(row.last_error.as_deref(), Some("login-unverified"));
    // Inside the backoff: no new attempt.
    collect(&r.h, None);
    assert_eq!(r.calls.lock().unwrap().len(), 1);
    let _ = &r.clock;
}

#[test]
fn a_cache_only_pass_makes_no_relogin_attempt() {
    let r = quarantined(true);
    relogin(&r, "new");
    let entry = collect(&r.h, Some(&BTreeSet::new())).remove("1").unwrap();
    assert_eq!(entry.sentinel.as_deref(), Some(USAGE_RELOGIN_REQUIRED));
    assert!(r.calls.lock().unwrap().is_empty());
}

#[test]
fn anything_short_of_a_usable_new_login_stays_quarantined() {
    let r = quarantined(true);
    // Expired, and accessToken-only: neither is a login to verify.
    let expired = cred(&r.h, "exp", -60.0);
    std::fs::write(r.h.home.join(".claude").join(".credentials.json"), &expired).unwrap();
    assert_eq!(
        collect(&r.h, None)["1"].sentinel.as_deref(),
        Some(USAGE_RELOGIN_REQUIRED)
    );
    std::fs::write(
        r.h.home.join(".claude").join(".credentials.json"),
        r#"{"claudeAiOauth": {"accessToken": "at-x", "expiresAt": 99999999999000}}"#,
    )
    .unwrap();
    assert_eq!(
        collect(&r.h, None)["1"].sentinel.as_deref(),
        Some(USAGE_RELOGIN_REQUIRED)
    );
    assert!(r.calls.lock().unwrap().is_empty());
}

#[test]
fn an_expired_active_held_back_this_tick_is_token_expired() {
    let h = Harness::new();
    h.fleet(1);
    h.make_live("account-1@example.test", 1);
    let expired = h.oauth_creds("sk-live-1", -3600.0);
    std::fs::write(h.home.join(".claude").join(".credentials.json"), &expired).unwrap();
    let calls = h.usage_returns(ok_usage());
    // Not in this pass's fetch set: no fetch, but the gap reads as expired.
    let only_two: BTreeSet<String> = ["2".to_owned()].into();
    let entries = collect(&h, Some(&only_two));
    assert_eq!(entries["1"].sentinel.as_deref(), Some(USAGE_TOKEN_EXPIRED));
    assert!(calls.lock().unwrap().is_empty());
}

// -- session profiles ---------------------------------------------------------

const SLOT_EMAIL: &str = "account2@example.com";

fn profile_dir(h: &Harness) -> std::path::PathBuf {
    let dir = h.sw.session_dir("2", SLOT_EMAIL);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn seed_session(h: &Harness, creds: &str, identity: Option<&str>) {
    let dir = profile_dir(h);
    std::fs::write(dir.join(".credentials.json"), creds).unwrap();
    if let Some(email) = identity {
        std::fs::write(
            dir.join(".claude.json"),
            pyjson::dumps(&json!({"oauthAccount": {"emailAddress": email}})),
        )
        .unwrap();
    }
}

fn make_session_live(h: &Harness) {
    let dir = profile_dir(h);
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    let pid = std::process::id();
    std::fs::write(
        dir.join("sessions").join(format!("{pid}.json")),
        format!("{{\"pid\": {pid}}}"),
    )
    .unwrap();
}

fn idle_row(creds: &str) -> AccountInfoRow {
    row(2, SLOT_EMAIL, false, creds)
}

fn session_harness() -> Harness {
    let h = Harness::new();
    h.write_sequence(&{
        let mut d = sample_sequence_data();
        d["accounts"]["2"]["email"] = json!(SLOT_EMAIL);
        d
    });
    h.on_profile(|_| None);
    h
}

#[test]
fn fresh_session_credentials_fetch_read_only() {
    let h = session_harness();
    let session = h.oauth_creds("sk-session", 3600.0);
    seed_session(&h, &session, Some(SLOT_EMAIL));
    make_session_live(&h);
    let calls = h.usage_returns(ok_usage());
    let rec =
        h.sw.fetch_account_usage(&idle_row(&h.oauth_creds("sk-backup", 3600.0)), None, None);
    assert_eq!(rec.usage, Some(usage()));
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].1, session);
    assert!(calls[0].2, "read-only: is_active");
}

#[test]
fn a_refused_session_credential_is_stamped_and_not_asked_again() {
    let h = session_harness();
    let session = h.oauth_creds("sk-session", 3600.0);
    seed_session(&h, &session, Some(SLOT_EMAIL));
    make_session_live(&h);
    let calls = h.usage_returns(UsageOutcome {
        error: Some("http-401".into()),
        ..Default::default()
    });
    let rec = h.sw.fetch_account_usage(&idle_row("{}"), None, None);
    assert_eq!(rec.sentinel.as_deref(), Some(USAGE_TOKEN_EXPIRED));
    let stamp = oauth::access_token_fingerprint(&session);
    assert_eq!(rec.rejected_fp, stamp);
    let again =
        h.sw.fetch_account_usage(&idle_row("{}"), stamp.as_deref(), None);
    assert_eq!(again, FetchRecord::sentinel(USAGE_TOKEN_EXPIRED));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn an_expired_session_credential_with_a_live_session_is_expired() {
    let h = session_harness();
    seed_session(&h, &h.oauth_creds("sk-session", -60.0), Some(SLOT_EMAIL));
    make_session_live(&h);
    let calls = h.usage_returns(ok_usage());
    let rec = h.sw.fetch_account_usage(&idle_row("{}"), None, None);
    assert_eq!(rec, FetchRecord::sentinel(USAGE_TOKEN_EXPIRED));
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn a_live_session_without_profile_credentials_serves_the_backup_read_only() {
    let h = session_harness();
    make_session_live(&h);
    let backup = h.oauth_creds("sk-backup", 3600.0);
    let calls = h.usage_returns(ok_usage());
    h.sw.fetch_account_usage(&idle_row(&backup), None, None);
    assert_eq!(calls.lock().unwrap()[0], ("2".into(), backup, true));

    let expired = h.oauth_creds("sk-backup", -60.0);
    assert_eq!(
        h.sw.fetch_account_usage(&idle_row(&expired), None, None),
        FetchRecord::sentinel(USAGE_TOKEN_EXPIRED)
    );
}

#[test]
fn a_drifted_profile_falls_back_to_the_backup_path() {
    let h = session_harness();
    seed_session(
        &h,
        &h.oauth_creds("sk-other", 3600.0),
        Some("someone@else.com"),
    );
    make_session_live(&h);
    let backup = h.oauth_creds("sk-backup", 3600.0);
    let gated = Arc::new(Mutex::new(Vec::new()));
    let g = gated.clone();
    h.on_usage(move |_, call| {
        g.lock()
            .unwrap()
            .push((call.credentials.to_owned(), call.is_active, call.via_gate));
        ok_usage()
    });
    h.sw.fetch_account_usage(&idle_row(&backup), None, None);
    assert_eq!(*gated.lock().unwrap(), vec![(backup, false, true)]);
}

#[test]
fn an_exited_session_ahead_of_the_backup_is_adopted() {
    let h = session_harness();
    let backup = h.oauth_creds("sk-backup", -3600.0);
    h.sw.write_account_credentials("2", SLOT_EMAIL, &backup)
        .unwrap();
    let session = h.oauth_creds("sk-session", 7200.0);
    seed_session(&h, &session, Some(SLOT_EMAIL));
    let calls = h.usage_returns(ok_usage());
    h.sw.fetch_account_usage(&idle_row(&backup), None, None);
    assert_eq!(h.sw.read_account_credentials("2", SLOT_EMAIL), session);
    // The idle path, refresh included, on the adopted credential.
    assert_eq!(calls.lock().unwrap()[0], ("2".into(), session, false));
}

#[test]
fn a_failed_adoption_never_fails_the_fetch() {
    let h = session_harness();
    let backup = h.oauth_creds("sk-backup", -3600.0);
    h.sw.write_account_credentials("2", SLOT_EMAIL, &backup)
        .unwrap();
    let session = h.oauth_creds("sk-session", 7200.0);
    seed_session(&h, &session, Some(SLOT_EMAIL));
    h.inject(|f| match f {
        crate::switcher::Fault::AccountLock => Err(injected("lock file")),
        _ => Ok(()),
    });
    let calls = h.usage_returns(ok_usage());
    let rec = h.sw.fetch_account_usage(&idle_row(&backup), None, None);
    assert_eq!(rec.usage, Some(usage()));
    // Undecided: the profile is read read-only, never the backup's grant.
    assert_eq!(calls.lock().unwrap()[0], ("2".into(), session, true));
}

#[test]
fn no_session_profile_uses_the_backup_path() {
    let h = session_harness();
    let backup = h.oauth_creds("sk-backup", 3600.0);
    let calls = h.usage_returns(ok_usage());
    h.sw.fetch_account_usage(&idle_row(&backup), None, None);
    assert_eq!(calls.lock().unwrap()[0], ("2".into(), backup, false));
}

#[test]
fn the_default_login_polled_from_another_profile_is_not_refreshed() {
    let h = Harness::new();
    h.mock_claude_config();
    h.sw.setup_directories().unwrap();
    let profile =
        h.sw.backup_dir
            .join("sessions")
            .join("2-account2_example.com");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join(".claude.json"),
        r#"{"oauthAccount": {"emailAddress": "account2@example.com"}}"#,
    )
    .unwrap();
    let env = h
        .env
        .clone()
        .with_var("CLAUDE_CONFIG_DIR", profile.as_os_str());
    let sw =
        crate::switcher::Switcher::at(env, h.sw.console.clone(), false, h.sw.backup_dir.clone());
    let n = Arc::new(AtomicUsize::new(0));
    let c = n.clone();
    sw.hooks.set_usage(Arc::new(move |_, _| {
        c.fetch_add(1, Ordering::SeqCst);
        ok_usage()
    }));
    let expired = h.oauth_creds("sk-default", -3600.0);
    let rec = sw.fetch_account_usage(&row(1, "test@example.com", false, &expired), None, None);
    assert_eq!(rec, FetchRecord::sentinel(USAGE_TOKEN_EXPIRED));
    assert_eq!(n.load(Ordering::SeqCst), 0);
    // A slot nobody is logged into still takes the gated path.
    let rec = sw.fetch_account_usage(&row(3, "idle@example.com", false, &expired), None, None);
    assert_eq!(rec.usage, Some(usage()));
}
