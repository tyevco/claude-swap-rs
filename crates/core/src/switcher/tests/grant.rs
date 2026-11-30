//! The consume gate and stash adoption. Ports `test_switcher.py`'s
//! `TestConsumeGate`, `TestStoreResolutionParity` (the consume half),
//! `TestConsumeGateLockFailures`, `TestPermanentlyUnreadableStashRow`,
//! `TestGateUltraReviewFixes`, `TestStashReaderUnreadableVsAbsent` and
//! `test_gate_success_never_touches_live_store`. Python patches
//! `oauth.try_refresh_oauth_credentials`; here [`Harness::on_refresh`] stands
//! in for the token endpoint. Tests whose subject is a later slice's caller
//! (`_freshen_target`, `_fetch_active_usage`, the autoswitch tick) stay with
//! that slice; where they pin a gate outcome, a gate-level test below covers
//! that outcome.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use serde_json::{Map, Value, json};

use crate::credentials::ActiveCredentials;
use crate::oauth::{self, RefreshOutcome};
use crate::session::mark_session_stale;
use crate::switcher::Fault;
use crate::switcher::testkit::*;
use crate::{Error, Platform, pyjson, testlog};

const EMAIL: &str = "test@example.com";

fn creds(at: &str, rt: &str, expires_at: i64) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": at, "refreshToken": rt, "expiresAt": expires_at}}))
}

fn old() -> String {
    creds("sk-old", "rt-old", 1000)
}

fn new() -> String {
    creds("sk-new", "rt-new", 9_999_999_999_000)
}

fn fp(c: &str) -> Option<String> {
    oauth::credential_fingerprint(c)
}

fn ok(c: &str) -> RefreshOutcome {
    RefreshOutcome {
        credentials: Some(c.to_owned()),
        ..Default::default()
    }
}

/// `_switcher`: the sample roster with slot 1 as `test@example.com`.
fn gate() -> Harness {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["1"]["email"] = json!(EMAIL);
    h.write_sequence(&data);
    h
}

/// `gate()` with slot 1 storing `stored`.
fn gate_with(stored: &str) -> Harness {
    let h = gate();
    h.sw.write_account_credentials("1", EMAIL, stored).unwrap();
    h
}

fn context(pairs: &[(&str, Option<String>)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| {
            (
                (*k).to_owned(),
                v.clone().map_or(Value::Null, Value::String),
            )
        })
        .collect()
}

/// A prior gate consumed `consumed`'s grant and could not persist
/// `successor`; the store still holds `consumed`.
fn stash_successor_of(h: &Harness, successor: &str, consumed: &str, reason: &str) -> String {
    h.sw.store()
        .write_unclaimed_credential(
            successor,
            context(&[
                ("reason", Some(reason.into())),
                ("configSlot", Some("1".into())),
                ("consumedFp", fp(consumed)),
                ("fingerprint", fp(successor)),
            ]),
        )
        .unwrap()
}

fn stash_new_of_old(h: &Harness) -> String {
    stash_successor_of(h, &new(), &old(), "consume-gate-persist-lock-failed")
}

fn stored(h: &Harness) -> String {
    h.sw.read_account_credentials("1", EMAIL)
}

fn consume(h: &Harness, snapshot: &str) -> RefreshOutcome {
    h.sw.consume_backup_grant("1", EMAIL, snapshot)
}

/// A hook that fails the test if anything is POSTed.
fn no_post(h: &Harness) -> Arc<Mutex<Vec<String>>> {
    h.refresh_returns(RefreshOutcome::failed("must-not-post"))
}

fn seed_profile(h: &Harness, profile: &str) -> std::path::PathBuf {
    let dir = h.sw.session_dir("1", EMAIL);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".credentials.json"), profile).unwrap();
    dir
}

fn refresh_lines() -> Vec<String> {
    testlog::records()
        .into_iter()
        .map(|r| r.message)
        .filter(|m| m.starts_with("Refresh "))
        .collect()
}

fn root() -> bool {
    #[cfg(unix)]
    {
        (unsafe { libc::geteuid() }) == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(unix)]
fn chmod(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

// -- TestConsumeGate ----------------------------------------------------------

#[test]
fn gate_rereads_under_lock_and_posts_rereread_bytes() {
    let fresher = creds("sk-fresher", "rt-fresher", 2000);
    let h = gate_with(&fresher);
    let posted = h.refresh_returns(ok(&new()));
    // The caller holds a stale snapshot; the gate must ignore it.
    let result = consume(&h, &old());
    assert_eq!(*posted.lock().unwrap(), vec![fresher]);
    assert_eq!(result.credentials, Some(new()));
    assert_eq!(stored(&h), new());
}

#[test]
fn gate_cas_persist_detects_racing_writer() {
    let h = gate_with(&old());
    let racer = creds("sk-racer", "rt-racer", 8_888_888_888_000);
    let other = h.switcher();
    let racer2 = racer.clone();
    h.on_refresh(move |_| {
        // While the POST is in flight, another writer replaces the backup.
        other
            .store()
            .write_account_credentials("1", EMAIL, &racer2)
            .unwrap();
        ok(&new())
    });
    let result = consume(&h, &old());
    assert_eq!(stored(&h), racer);
    assert_eq!(result.credentials, Some(racer));
    assert_eq!(result.error, None);
    assert!(
        !h.sw.list_unclaimed_credentials().is_empty(),
        "consumed successor must be stashed, never discarded"
    );
}

#[test]
fn a_refresh_is_bracketed_in_the_log() {
    let h = gate_with(&old());
    h.refresh_returns(ok(&new()));
    testlog::capture();
    consume(&h, &old());
    let head = |c: &str| fp(c).unwrap()[..19].to_owned();
    assert_eq!(
        refresh_lines(),
        vec![
            format!("Refresh starting for account 1 ({}).", head(&old())),
            format!(
                "Refresh for account 1 saved its successor ({}).",
                head(&new())
            ),
        ]
    );
    let text = testlog::text();
    assert!(!text.contains("rt-old") && !text.contains("rt-new"));
}

#[test]
fn a_refresh_without_a_successor_says_how_it_ended() {
    let h = gate_with(&old());
    h.refresh_returns(RefreshOutcome::failed("invalid_grant"));
    testlog::capture();
    consume(&h, &old());
    assert_eq!(
        refresh_lines(),
        vec![
            format!(
                "Refresh starting for account 1 ({}).",
                &fp(&old()).unwrap()[..19]
            ),
            "Refresh for account 1 ended without a successor (invalid_grant).".to_owned(),
        ]
    );
}

#[test]
fn an_interrupted_refresh_leaves_only_its_start_line() {
    let h = gate_with(&old());
    h.on_refresh(|_| panic!("interrupted (injected)"));
    testlog::capture();
    let r = catch_unwind(AssertUnwindSafe(|| consume(&h, &old())));
    assert!(r.is_err());
    assert_eq!(
        refresh_lines(),
        vec![format!(
            "Refresh starting for account 1 ({}).",
            &fp(&old()).unwrap()[..19]
        )]
    );
}

#[test]
fn a_declined_refresh_writes_no_start_line() {
    let h = gate_with(&old());
    h.sw.write_credentials(&old()).unwrap();
    let posted = no_post(&h);
    testlog::capture();
    consume(&h, &old());
    assert!(posted.lock().unwrap().is_empty());
    assert!(refresh_lines().is_empty());
}

#[test]
fn gate_leaves_a_grant_the_live_login_holds() {
    let h = gate_with(&old());
    h.sw.write_credentials(&creds("sk-live", "rt-old", 1000))
        .unwrap();
    let posted = no_post(&h);
    let result = consume(&h, &old());
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(result.error.as_deref(), Some("live-login"));
    assert_eq!(result.credentials, None);
    assert_eq!(result.consumed_fp, fp(&old()));
    assert_eq!(stored(&h), old());
}

#[test]
fn gate_refreshes_when_the_live_login_is_another_grant() {
    let h = gate_with(&old());
    h.sw.write_credentials(&creds("sk-live", "rt-other", 1000))
        .unwrap();
    let posted = h.refresh_returns(ok(&new()));
    let result = consume(&h, &old());
    assert_eq!(posted.lock().unwrap().len(), 1);
    assert_eq!(result.error, None);
    assert_eq!(stored(&h), new());
}

#[test]
fn gate_refreshes_when_there_is_no_live_login() {
    let h = gate_with(&old());
    h.active_reads(ActiveCredentials {
        value: Some(String::new()),
        keychain_unavailable: false,
        degraded: false,
    });
    let posted = h.refresh_returns(ok(&new()));
    let result = consume(&h, &old());
    assert_eq!(posted.lock().unwrap().len(), 1);
    assert_eq!(result.error, None);
}

#[test]
fn gate_defers_when_the_live_login_cannot_be_read_for_certain() {
    let cases = [
        ("read-error", None, false, false),
        ("keychain-unavailable", Some(String::new()), true, true),
        // The Keychain read failed and the fallback file answered with another
        // account's login: the Keychain may still hold this grant.
        (
            "fallback-served",
            Some(creds("a", "rt-other", 1000)),
            false,
            true,
        ),
    ];
    for (id, value, keychain_unavailable, degraded) in cases {
        let h = gate_with(&old());
        h.active_reads(ActiveCredentials {
            value,
            keychain_unavailable,
            degraded,
        });
        let posted = no_post(&h);
        let result = consume(&h, &old());
        assert!(posted.lock().unwrap().is_empty(), "{id}");
        assert_eq!(result.error.as_deref(), Some("transient"), "{id}");
        assert_eq!(result.credentials, None, "{id}");
        assert_eq!(stored(&h), old(), "{id}");
    }
}

#[test]
fn gate_prefers_newer_session_profile_lineage() {
    // A dead session profile holding a NEWER lineage than the backup means
    // the backup's rt is the consumed predecessor.
    let h = gate_with(&old());
    let profile_newer = creds("sk-prof", "rt-prof", 5000);
    seed_profile(&h, &profile_newer);
    let posted = h.refresh_returns(ok(&new()));
    consume(&h, &old());
    assert_eq!(*posted.lock().unwrap(), vec![profile_newer]);
}

#[test]
fn gate_invalid_grant_returns_error_without_persist() {
    let h = gate_with(&old());
    h.refresh_returns(RefreshOutcome::failed("invalid_grant"));
    let result = consume(&h, &old());
    assert_eq!(result.error.as_deref(), Some("invalid_grant"));
    assert_eq!(stored(&h), old());
}

#[cfg(unix)]
#[test]
fn an_unreadable_stash_manifest_defers_instead_of_posting() {
    if root() {
        return;
    }
    let h = gate_with(&old());
    stash_successor_of(&h, &new(), &old(), "consume-gate-persist-failed");
    let manifest = h.sw.credentials_dir.join(".unclaimed-manifest.json");
    chmod(&manifest, 0o000);
    let posted = h.refresh_returns(ok(&new()));
    let result = consume(&h, &old());
    chmod(&manifest, 0o600);
    assert!(
        posted.lock().unwrap().is_empty(),
        "POSTed the spent generation while its successor sat in a stash the gate could not see"
    );
    assert_eq!(result.error.as_deref(), Some("stash-unreadable"));
}

#[test]
fn the_purge_exit_the_fail_closed_message_names_actually_works() {
    let h = gate_with(&old());
    stash_successor_of(&h, &new(), &old(), "consume-gate-persist-failed");
    std::fs::write(
        h.sw.credentials_dir.join(".unclaimed-manifest.json"),
        "{not json at all",
    )
    .unwrap();

    // 1. the operator can SEE the orphan, by glob, with no readable rows
    let listed = h.sw.list_unclaimed_credentials();
    assert!(!listed.is_empty(), "corrupt manifest hid the orphan");
    // 2. and can DROP it: the mutator does not refuse on corrupt
    for entry_id in listed.keys() {
        h.sw.store().remove_unclaimed_credential(entry_id).unwrap();
    }
    // 3. after which nothing is at risk and the slot moves again
    assert!(!h.sw.store().stash_entry_files_exist());
    let posted = h.refresh_returns(ok(&new()));
    let result = consume(&h, &old());
    assert_eq!(*posted.lock().unwrap(), vec![old()]);
    assert_eq!(result.error, None);
}

#[test]
fn a_corrupt_manifest_with_orphan_entries_fails_closed() {
    let h = gate_with(&old());
    stash_successor_of(&h, &new(), &old(), "consume-gate-persist-failed");
    std::fs::write(
        h.sw.credentials_dir.join(".unclaimed-manifest.json"),
        "{not json at all",
    )
    .unwrap();
    let posted = h.refresh_returns(RefreshOutcome::failed("invalid_grant"));
    let result = consume(&h, &old());
    assert!(
        posted.lock().unwrap().is_empty(),
        "POSTed a spent grant with a successor on disk"
    );
    assert_eq!(result.error.as_deref(), Some("stash-unreadable"));
}

#[test]
fn a_corrupt_manifest_still_posts_rather_than_deadlocking() {
    // CORRUPT with nothing to protect: no entry files, so `{}` is provably
    // "nothing pending".
    let h = gate_with(&old());
    std::fs::create_dir_all(&h.sw.credentials_dir).unwrap();
    std::fs::write(
        h.sw.credentials_dir.join(".unclaimed-manifest.json"),
        "{not json at all",
    )
    .unwrap();
    let posted = h.refresh_returns(ok(&new()));
    let result = consume(&h, &old());
    assert_eq!(
        *posted.lock().unwrap(),
        vec![old()],
        "a corrupt manifest froze the slot"
    );
    assert_eq!(result.error, None);
}

#[test]
fn a_readable_empty_manifest_still_posts() {
    let h = gate_with(&old());
    let posted = h.refresh_returns(ok(&new()));
    let result = consume(&h, &old());
    assert_eq!(*posted.lock().unwrap(), vec![old()]);
    assert_eq!(result.error, None);
}

#[test]
fn a_removed_slot_defers_instead_of_posting_the_snapshot() {
    // No stored credential for slot 1: `cswap remove` landed first.
    let h = gate();
    let posted = h.refresh_returns(ok(&new()));
    let result = consume(&h, &old());
    assert!(
        posted.lock().unwrap().is_empty(),
        "spent a grant for a slot that no longer exists"
    );
    assert_eq!(result.error.as_deref(), Some("transient"));
    assert!(
        h.sw.list_unclaimed_credentials().is_empty(),
        "stashed a successor for an account the user deleted"
    );
}

#[test]
fn an_absent_slot_defers_even_when_a_newer_profile_exists() {
    let h = gate();
    seed_profile(&h, &creds("sk-prof", "rt-prof", 9_999_999_999_000));
    let posted = h.refresh_returns(ok(&new()));
    let result = consume(&h, &old());
    assert!(
        posted.lock().unwrap().is_empty(),
        "healed a removed slot from its surviving profile"
    );
    assert_eq!(result.error.as_deref(), Some("transient"));
    assert!(
        stored(&h).is_empty(),
        "resurrected the slot's stored credential from the profile"
    );
}

// -- TestStoreResolutionParity ------------------------------------------------

#[test]
fn securestorage_env_refuses_consume() {
    let h = Harness::with_env(Platform::Linux, |env| {
        env.with_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/tmp/other")
    });
    h.write_sequence(&sample_sequence_data());
    let c = creds("a", "rt", 1000);
    h.sw.write_account_credentials("1", EMAIL, &c).unwrap();
    let posted = no_post(&h);
    let result = h.sw.consume_backup_grant("1", EMAIL, &c);
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(result.error.as_deref(), Some("store-unmirrored"));
}

#[test]
fn normal_env_unaffected() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    let c = creds("a", "rt", 1000);
    h.sw.write_account_credentials("1", EMAIL, &c).unwrap();
    let fresh = creds("b", "rt2", 9_999_999_999_000);
    h.refresh_returns(ok(&fresh));
    let result = h.sw.consume_backup_grant("1", EMAIL, &c);
    assert_eq!(result.credentials, Some(fresh));
}

// -- TestConsumeGateLockFailures ----------------------------------------------

fn held() -> Error {
    Error::Lock("held elsewhere (injected)".into())
}

#[test]
fn lock_failure_before_post_is_transient() {
    let h = gate_with(&old());
    h.inject(|at| match at {
        Fault::AccountLock => Err(held()),
        _ => Ok(()),
    });
    let posted = no_post(&h);
    let out = consume(&h, &old());
    assert!(posted.lock().unwrap().is_empty(), "nothing consumed");
    assert_eq!(out.error.as_deref(), Some("transient"));
}

#[test]
fn lock_failure_after_post_stashes_successor() {
    let h = gate_with(&old());
    let calls = AtomicUsize::new(0);
    h.inject(move |at| match at {
        // The second account-lock window (the CAS persist) fails.
        Fault::AccountLock if calls.fetch_add(1, Ordering::SeqCst) == 1 => Err(held()),
        _ => Ok(()),
    });
    h.refresh_returns(ok(&new()));
    let out = consume(&h, &old());
    // The successor survives: returned to the caller AND stashed.
    assert_eq!(out.credentials, Some(new()));
    assert_eq!(out.error.as_deref(), Some("transient"));
    assert!(out.stashed);
    let stash = h.sw.list_unclaimed_credentials();
    assert_eq!(stash.len(), 1, "successor must be stashed");
    let row = stash.values().next().unwrap();
    assert_eq!(row["reason"], "consume-gate-persist-lock-failed");
    assert_eq!(row["consumedFp"], json!(fp(&old())));
}

// -- TestPermanentlyUnreadableStashRow ----------------------------------------

#[cfg(unix)]
#[test]
fn ten_passes_name_the_condition_instead_of_network() {
    if root() {
        return;
    }
    let h = gate_with(&old());
    let entry_id = stash_new_of_old(&h);
    let entry =
        h.sw.credentials_dir
            .join(format!(".unclaimed-{entry_id}.enc"));
    chmod(&entry, 0o000);
    let posted = no_post(&h);
    let errors: std::collections::BTreeSet<_> =
        (0..10).map(|_| consume(&h, &old()).error).collect();
    chmod(&entry, 0o600);
    assert!(
        posted.lock().unwrap().is_empty(),
        "the spent generation must never be POSTed"
    );
    assert_eq!(
        errors,
        [Some("stash-unreadable".to_owned())].into_iter().collect()
    );
    assert!(h.sw.list_unclaimed_credentials().contains_key(&entry_id));
}

// -- TestGateUltraReviewFixes -------------------------------------------------

#[test]
fn a_cas_conflict_stash_does_not_accumulate_forever() {
    let third = creds("sk-3rd", "rt-3rd", 9_999_999_999_000);
    let h = gate_with(&old());
    // A third party replaces the lineage while the POST is in flight, so the
    // post-POST CAS re-read sees THIRD.
    let other = h.switcher();
    let third2 = third.clone();
    h.on_refresh(move |_| {
        other
            .store()
            .write_account_credentials("1", EMAIL, &third2)
            .unwrap();
        ok(&new())
    });
    let out = consume(&h, &old());
    assert_eq!(out.credentials, Some(third.clone()));
    assert!(
        !h.sw.list_unclaimed_credentials().is_empty(),
        "the consumed successor must be preserved"
    );

    // A later pass runs adoption against the store's CURRENT generation.
    let adopted = h.sw.adopt_stashed_successor("1", EMAIL, &third).unwrap();
    assert_eq!(adopted, None, "correctly not adopted (dead branch)");
    let manifest = h.sw.store().read_stash_manifest();
    assert!(
        !manifest
            .values()
            .any(|m| m["reason"] == "consume-gate-cas-conflict"),
        "a CAS-conflict entry stays pending forever"
    );
}

#[test]
fn no_store_read_happens_before_the_consume_lock() {
    let h = gate_with(&old());
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let seen = order.clone();
    h.inject(move |at| {
        match at {
            Fault::ConsumeLock { .. } => seen.lock().unwrap().push("consume-lock"),
            Fault::ReadAccountCredentialsEx { .. } => seen.lock().unwrap().push("read"),
            _ => {}
        }
        Ok(())
    });
    h.refresh_returns(ok(&new()));
    consume(&h, &old());
    let order = order.lock().unwrap();
    assert_eq!(
        order.first(),
        Some(&"consume-lock"),
        "order was {order:?}: the store is read before the consume lock"
    );
    assert!(order.contains(&"read"), "premise: the gate re-reads");
}

#[test]
fn contention_reports_its_own_kind_not_transient() {
    let h = gate_with(&old());
    h.inject(|at| match at {
        Fault::ConsumeLock { .. } => Err(held()),
        _ => Ok(()),
    });
    let out = consume(&h, &old());
    assert_eq!(out.error.as_deref(), Some("consume-busy"));
}

#[test]
fn persist_oserror_after_post_stashes_and_never_raises() {
    let h = gate_with(&old());
    let post_done = Arc::new(AtomicBool::new(false));
    let flag = post_done.clone();
    h.inject(move |at| match at {
        Fault::WriteAccountCredentials { .. } if flag.load(Ordering::SeqCst) => {
            Err(injected("No space left on device"))
        }
        _ => Ok(()),
    });
    h.on_refresh(move |_| {
        post_done.store(true, Ordering::SeqCst);
        ok(&new())
    });
    let out = consume(&h, &old());
    // Never fails, never discards the successor, and does NOT report success:
    // the slot still holds the consumed generation.
    assert_eq!(out.error.as_deref(), Some("transient"));
    assert_eq!(out.credentials, Some(new()));
    assert!(out.stashed);
    assert!(!h.sw.list_unclaimed_credentials().is_empty());
}

#[test]
fn persist_and_stash_both_failing_is_reported_as_unstashed() {
    // The gate-level half of `test_persist_and_stash_both_failing_still_never_raises`
    // and `test_an_unpersisted_successor_is_not_reported_as_stashed`.
    let h = gate_with(&old());
    let post_done = Arc::new(AtomicBool::new(false));
    let flag = post_done.clone();
    h.inject(move |at| match at {
        Fault::WriteAccountCredentials { .. } | Fault::WriteUnclaimed
            if flag.load(Ordering::SeqCst) =>
        {
            Err(injected("No space left on device"))
        }
        _ => Ok(()),
    });
    h.on_refresh(move |_| {
        post_done.store(true, Ordering::SeqCst);
        ok(&new())
    });
    testlog::capture();
    let out = consume(&h, &old());
    assert_eq!(out.error.as_deref(), Some("transient"));
    assert_eq!(out.credentials, Some(new()), "survives only in the outcome");
    assert!(!out.stashed, "nothing was parked");
    assert!(h.sw.list_unclaimed_credentials().is_empty());
    assert!(
        testlog::at(log::Level::Error)
            .iter()
            .any(|m| m.contains("could not be persisted or stashed"))
    );
}

#[test]
fn a_store_unreadable_after_the_post_stashes_and_demotes() {
    // The gate-level half of `TestUnreadableBackupIsNotAbsent`: unreadable is
    // not "removed", whose reason does not demote.
    let h = gate_with(&old());
    let reads = AtomicUsize::new(0);
    h.inject(move |at| match at {
        Fault::ReadAccountCredentialsEx { .. } if reads.fetch_add(1, Ordering::SeqCst) == 1 => {
            Err(injected("keychain locked"))
        }
        _ => Ok(()),
    });
    h.refresh_returns(ok(&new()));
    let out = consume(&h, &old());
    assert_eq!(out.error.as_deref(), Some("transient"));
    assert!(out.stashed);
    assert_eq!(stored(&h), old(), "nothing rewritten");
    let stash = h.sw.list_unclaimed_credentials();
    assert_eq!(
        stash.values().next().unwrap()["reason"],
        "consume-gate-store-unreadable"
    );
}

#[test]
fn failure_outcome_carries_consumed_fp_of_posted_bytes() {
    let fresher = creds("sk-fresher", "rt-fresher", 2000);
    let h = gate_with(&fresher);
    h.refresh_returns(RefreshOutcome::failed("invalid_grant"));
    let out = consume(&h, &old());
    assert_eq!(out.error.as_deref(), Some("invalid_grant"));
    assert_eq!(out.consumed_fp, fp(&fresher));
    assert_ne!(out.consumed_fp, fp(&old()));
}

#[test]
fn concurrent_gates_consume_only_one_grant() {
    let h = gate_with(&old());
    let posted = Arc::new(Mutex::new(Vec::<String>::new()));
    let in_post = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let (seen, entered, go) = (posted.clone(), in_post.clone(), release.clone());
    let slow: RefreshFn = Arc::new(move |c: &str| {
        let rt = oauth::extract_oauth_data(c).unwrap()["refreshToken"]
            .as_str()
            .unwrap()
            .to_owned();
        seen.lock().unwrap().push(rt);
        entered.wait();
        go.wait();
        ok(&new())
    });
    // Each thread gets its own switcher (the cross-process shape).
    let (a, b) = (h.switcher(), h.switcher());
    a.hooks.set_refresh(slow.clone());
    b.hooks.set_refresh(slow);
    let (ra, rb) = std::thread::scope(|scope| {
        let ta = scope.spawn(|| a.consume_backup_grant("1", EMAIL, &old()));
        in_post.wait();
        let tb = scope.spawn(|| b.consume_backup_grant("1", EMAIL, &old()));
        // b must be parked on the consume lock.
        std::thread::sleep(std::time::Duration::from_millis(300));
        release.wait();
        (ta.join().unwrap(), tb.join().unwrap())
    });
    assert_eq!(
        *posted.lock().unwrap(),
        vec!["rt-old".to_owned()],
        "one grant consumed exactly once"
    );
    for r in [ra, rb] {
        assert_eq!(r.error, None);
        assert_eq!(r.credentials, Some(new()));
    }
}

#[test]
fn next_gate_pass_adopts_stashed_successor() {
    let h = gate_with(&old());
    stash_new_of_old(&h);
    let posted = no_post(&h);
    let out = consume(&h, &old());
    assert!(
        posted.lock().unwrap().is_empty(),
        "no second grant consumed"
    );
    assert_eq!(out.error, None);
    assert_eq!(out.credentials, Some(new()));
    assert_eq!(stored(&h), new());
    assert!(h.sw.list_unclaimed_credentials().is_empty());
}

#[test]
fn slot_removed_mid_post_stashes_instead_of_resurrecting() {
    let h = gate_with(&old());
    let other = h.switcher();
    h.on_refresh(move |_| {
        other.store().delete_account_credentials("1", EMAIL);
        ok(&new())
    });
    let out = consume(&h, &old());
    assert_eq!(out.error, None, "the grant did rotate");
    assert_eq!(stored(&h), "", "removed slot must stay empty");
    assert!(!h.sw.list_unclaimed_credentials().is_empty());
}

#[test]
fn stale_marked_profile_never_supersedes_backup() {
    let reimported = creds("sk-readd", "rt-readd", 1000);
    let h = gate_with(&reimported);
    let dir = seed_profile(&h, &creds("sk-stale", "rt-stale", 999_999));
    assert!(mark_session_stale(&h.env, &dir));
    let posted = h.refresh_returns(ok(&new()));
    h.sw.consume_backup_grant("1", EMAIL, &reimported);
    assert_eq!(*posted.lock().unwrap(), vec![reimported]);
}

#[test]
fn the_consume_lock_is_released_even_when_the_post_raises() {
    let h = gate_with(&old());
    h.on_refresh(|_| panic!("boom (injected)"));
    assert!(catch_unwind(AssertUnwindSafe(|| consume(&h, &old()))).is_err());
    h.refresh_returns(ok(&new()));
    let out = consume(&h, &old());
    assert_ne!(out.error.as_deref(), Some("consume-busy"));
}

#[test]
fn a_foreign_profile_never_supersedes_the_backup() {
    let backup = creds("sk-bk", "rt-bk", 1000);
    let h = gate_with(&backup);
    // A profile on a NEWER generation, but logged in as another account.
    let dir = seed_profile(&h, &creds("sk-foreign", "rt-foreign", 999_999));
    h.sw.write_json(
        &dir.join(".claude.json"),
        json!({"oauthAccount": {
            "emailAddress": "SOMEONE-ELSE@example.com", "accountUuid": "other-uuid",
            "organizationUuid": "", "organizationName": ""}})
        .as_object()
        .unwrap(),
    )
    .unwrap();
    let posted = h.refresh_returns(ok(&new()));
    h.sw.consume_backup_grant("1", EMAIL, &backup);
    assert_eq!(*posted.lock().unwrap(), vec![backup]);
    assert!(!stored(&h).contains("rt-foreign"));
}

#[test]
fn an_older_profile_never_supersedes_the_backup() {
    let backup = creds("sk-bk", "rt-bk", 5000);
    let h = gate_with(&backup);
    seed_profile(&h, &creds("sk-pf", "rt-pf-SPENT", 1000));
    let posted = h.refresh_returns(ok(&new()));
    h.sw.consume_backup_grant("1", EMAIL, &backup);
    assert_eq!(*posted.lock().unwrap(), vec![backup]);
}

#[test]
fn unreadable_backup_defers_instead_of_posting_snapshot() {
    let h = gate();
    h.inject(|at| match at {
        Fault::ReadAccountCredentialsEx { .. } => Err(injected("keychain locked")),
        _ => Ok(()),
    });
    let posted = no_post(&h);
    let out = consume(&h, &old());
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(out.error.as_deref(), Some("transient"));
}

#[test]
fn an_unreadable_macos_backup_defers_instead_of_posting_snapshot() {
    // The same defer through the real store: a locked login Keychain.
    let h = Harness::on(Platform::MacOs);
    let mut data = sample_sequence_data();
    data["accounts"]["1"]["email"] = json!(EMAIL);
    h.write_sequence(&data);
    h.sw.write_account_credentials("1", EMAIL, &old()).unwrap();
    h.keychain.lock(true);
    let posted = no_post(&h);
    let out = consume(&h, &old());
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(out.error.as_deref(), Some("transient"));
}

#[test]
fn fresh_rotated_reread_adopted_without_second_consume() {
    let h = gate_with(&new());
    let posted = no_post(&h);
    let out = consume(&h, &old());
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(out.error, None);
    assert_eq!(out.credentials, Some(new()));
}

#[test]
fn a_failed_retire_does_not_unwind_a_completed_adoption() {
    for retire_fails in [false, true] {
        let h = gate_with(&old());
        stash_new_of_old(&h);
        h.inject(move |at| match at {
            Fault::RemoveUnclaimed { .. } if retire_fails => {
                Err(injected("No space left on device"))
            }
            _ => Ok(()),
        });
        let adopted = h.sw.adopt_stashed_successor("1", EMAIL, &old()).unwrap();
        assert_eq!(stored(&h), new(), "premise ({retire_fails})");
        assert_eq!(adopted, Some(new()), "retire_fails={retire_fails}");
    }
}

#[test]
fn a_failed_housekeeping_retire_does_not_abort_the_scan() {
    for byteless in [false, true] {
        let h = gate_with(&old());
        // Row A: dead, retired as housekeeping, scanned first.
        let dead_id = if byteless {
            let id =
                h.sw.store()
                    .write_unclaimed_credential(
                        &new(),
                        context(&[
                            ("configSlot", Some("1".into())),
                            ("reason", Some("consume-gate-persist-failed".into())),
                            ("consumedFp", fp(&old())),
                        ]),
                    )
                    .unwrap();
            std::fs::remove_file(h.sw.credentials_dir.join(format!(".unclaimed-{id}.enc")))
                .unwrap();
            id
        } else {
            h.sw.store()
                .write_unclaimed_credential(
                    &new(),
                    context(&[
                        ("configSlot", Some("1".into())),
                        ("reason", Some("consume-gate-cas-conflict".into())),
                        ("consumedFp", Some("sha256:gone".into())),
                    ]),
                )
                .unwrap()
        };
        // Row B: the adoptable successor, behind A.
        let live_id = stash_new_of_old(&h);
        let order: Vec<String> = h.sw.store().read_stash_manifest().keys().cloned().collect();
        assert_eq!(order, vec![dead_id.clone(), live_id], "premise");
        h.inject(move |at| match at {
            Fault::RemoveUnclaimed { entry_id } if entry_id == dead_id => {
                Err(injected("No space left on device"))
            }
            _ => Ok(()),
        });
        let adopted = h.sw.adopt_stashed_successor("1", EMAIL, &old()).unwrap();
        assert_eq!(adopted, Some(new()), "byteless={byteless}");
        assert_eq!(stored(&h), new());
    }
}

#[test]
fn a_byteless_non_matching_row_is_retired() {
    for bytes_survive in [true, false] {
        let h = gate_with(&new());
        // Keys against a generation the slot has already moved past.
        let entry_id = stash_new_of_old(&h);
        if !bytes_survive {
            std::fs::remove_file(
                h.sw.credentials_dir
                    .join(format!(".unclaimed-{entry_id}.enc")),
            )
            .unwrap();
        }
        let adopted = h.sw.adopt_stashed_successor("1", EMAIL, &new()).unwrap();
        assert_eq!(
            adopted, None,
            "premise: a non-matching row is never adopted"
        );
        let listed = h.sw.store().read_stash_manifest().contains_key(&entry_id);
        assert_eq!(listed, bytes_survive, "bytes_survive={bytes_survive}");
    }
}

#[test]
fn a_failed_session_invalidation_does_not_discard_the_adoption() {
    for store_write_lands in [true, false] {
        let h = gate_with(&old());
        stash_new_of_old(&h);
        h.inject(move |at| match at {
            // Only the post-write session invalidation fails.
            Fault::PostBackupWrite { .. } if store_write_lands => {
                Err(injected("Permission denied"))
            }
            // The store write itself fails: the slot never advances.
            Fault::WriteAccountCredentials { .. } if !store_write_lands => {
                Err(injected("Permission denied"))
            }
            _ => Ok(()),
        });
        let result = h.sw.adopt_stashed_successor("1", EMAIL, &old());
        if store_write_lands {
            assert_eq!(stored(&h), new(), "premise: the store took the write");
            assert_eq!(result.unwrap(), Some(new()));
        } else {
            assert_eq!(stored(&h), old(), "premise: the store rejected the write");
            assert!(matches!(result, Err(Error::Io(_))));
        }
    }
}

#[test]
fn an_unreadable_non_matching_row_does_not_abort_the_scan() {
    for row_a_readable in [true, false] {
        if !row_a_readable && (root() || cfg!(not(unix))) {
            continue;
        }
        let h = gate_with(&old());
        // Row A: non-matching (hits the dead-row classifier), bytes present.
        let row_a =
            h.sw.store()
                .write_unclaimed_credential(
                    &new(),
                    context(&[
                        ("reason", Some("consume-gate-persist-failed".into())),
                        ("configSlot", Some("1".into())),
                        ("consumedFp", Some("sha256:some-other-generation".into())),
                    ]),
                )
                .unwrap();
        let row_b = stash_new_of_old(&h);
        let order: Vec<String> = h.sw.store().read_stash_manifest().keys().cloned().collect();
        assert_eq!(order, vec![row_a.clone(), row_b], "premise");
        let path_a = h.sw.credentials_dir.join(format!(".unclaimed-{row_a}.enc"));
        #[cfg(unix)]
        if !row_a_readable {
            chmod(&path_a, 0o000);
        }
        let adopted = h.sw.adopt_stashed_successor("1", EMAIL, &old()).unwrap();
        #[cfg(unix)]
        chmod(&path_a, 0o600);
        let _ = &path_a;
        assert_eq!(adopted, Some(new()), "row_a_readable={row_a_readable}");
        assert!(
            h.sw.store().read_stash_manifest().contains_key(&row_a),
            "a row whose bytes are merely unreadable still holds a real credential"
        );
    }
}

// -- TestUltraReviewCoverageGaps ----------------------------------------------

#[test]
fn gate_success_never_touches_live_store() {
    let o = creds("a", "rt", 1000);
    let n = creds("b", "rt2", 9_999_999_999_000);
    let h = gate_with(&o);
    h.refresh_returns(ok(&n));
    let live = h.home.join(".claude").join(".credentials.json");
    let out = h.sw.consume_backup_grant("1", EMAIL, &o);
    assert_eq!(out.credentials, Some(n.clone()));
    assert!(!live.exists(), "the gate wrote the live store");
    assert_eq!(stored(&h), n);
}

// -- TestStashReaderUnreadableVsAbsent ----------------------------------------

/// The gate is only exercised here with the spent snapshot as input; the
/// adopted-successor path short-circuits before any POST.
fn post_rejects_spent(h: &Harness) -> Arc<Mutex<Vec<String>>> {
    let posted = Arc::new(Mutex::new(Vec::new()));
    let seen = posted.clone();
    h.on_refresh(move |c| {
        seen.lock().unwrap().push(c.to_owned());
        RefreshOutcome::failed("invalid_grant")
    });
    posted
}

fn entry_path(h: &Harness, id: &str) -> std::path::PathBuf {
    h.sw.credentials_dir.join(format!(".unclaimed-{id}.enc"))
}

#[cfg(unix)]
#[test]
fn row_a_unreadable_entry_does_not_post_the_spent_generation() {
    if root() {
        return;
    }
    let h = gate_with(&old());
    let path = entry_path(&h, &stash_new_of_old(&h));
    chmod(&path, 0o000);
    let posted = post_rejects_spent(&h);
    let out = consume(&h, &old());
    chmod(&path, 0o600);
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(out.error.as_deref(), Some("stash-unreadable"));
    assert!(!h.sw.list_unclaimed_credentials().is_empty());
}

#[test]
fn row_b_control_readable_entry_adopts() {
    let h = gate_with(&old());
    stash_new_of_old(&h);
    let posted = no_post(&h);
    let out = consume(&h, &old());
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(out.error, None);
    assert_eq!(out.credentials, Some(new()));
    assert!(h.sw.list_unclaimed_credentials().is_empty());
}

#[test]
fn row_c_control_nothing_stashed_posts_the_snapshot() {
    let h = gate_with(&old());
    let posted = post_rejects_spent(&h);
    let out = consume(&h, &old());
    assert_eq!(*posted.lock().unwrap(), vec![old()]);
    assert_eq!(out.error.as_deref(), Some("invalid_grant"));
}

#[test]
fn corrupt_entry_keeps_its_current_behaviour() {
    let h = gate_with(&old());
    std::fs::write(entry_path(&h, &stash_new_of_old(&h)), "not-valid-base64!!!").unwrap();
    let posted = post_rejects_spent(&h);
    let out = consume(&h, &old());
    assert_eq!(*posted.lock().unwrap(), vec![old()]);
    assert_eq!(out.error.as_deref(), Some("invalid_grant"));
    assert_eq!(stored(&h), old());
}

#[test]
fn undecodable_entry_bytes_are_corrupt_not_a_crash() {
    let h = gate_with(&old());
    std::fs::write(entry_path(&h, &stash_new_of_old(&h)), b"\xff\xfegarbled").unwrap();
    let posted = post_rejects_spent(&h);
    let out = consume(&h, &old());
    assert_eq!(posted.lock().unwrap().len(), 1);
    assert_eq!(out.error.as_deref(), Some("invalid_grant"));
    assert_eq!(stored(&h), old());
}

#[test]
fn row_d_absent_entry_bytes_terminate_instead_of_deferring() {
    let h = gate_with(&old());
    std::fs::remove_file(entry_path(&h, &stash_new_of_old(&h))).unwrap();
    let posted = post_rejects_spent(&h);
    let out = consume(&h, &old());
    assert_eq!(posted.lock().unwrap().len(), 1);
    assert_eq!(out.error.as_deref(), Some("invalid_grant"));
}

#[test]
fn absent_entry_is_retired_not_rescanned_forever() {
    let h = gate_with(&old());
    std::fs::remove_file(entry_path(&h, &stash_new_of_old(&h))).unwrap();
    post_rejects_spent(&h);
    consume(&h, &old());
    assert!(h.sw.list_unclaimed_credentials().is_empty());
}

#[cfg(unix)]
#[test]
fn unreadable_row_does_not_starve_a_readable_sibling() {
    if root() {
        return;
    }
    let h = gate_with(&old());
    let path = entry_path(&h, &stash_new_of_old(&h));
    chmod(&path, 0o000);
    let second = stash_new_of_old(&h);
    let posted = no_post(&h);
    let out = consume(&h, &old());
    chmod(&path, 0o600);
    assert!(posted.lock().unwrap().is_empty());
    assert_eq!(out.credentials, Some(new()), "error={:?}", out.error);
    assert!(!h.sw.list_unclaimed_credentials().contains_key(&second));
}

// -- live_login_holds ----------------------------------------------------------

#[test]
fn live_login_holds_is_false_without_a_refresh_token() {
    let h = gate();
    // No read is needed to answer: an access-token-only credential holds no
    // grant, whatever the live store says.
    h.active_reads(ActiveCredentials {
        value: None,
        keychain_unavailable: true,
        degraded: true,
    });
    assert_eq!(
        h.sw.live_login_holds(&pyjson::dumps(
            &json!({"claudeAiOauth": {"accessToken": "a"}})
        )),
        Some(false)
    );
}

// -- TestStashAndRetentionStore (through the switcher's listing) -------------

#[test]
fn safety_copy_write_and_list() {
    let h = Harness::new();
    h.init();
    let id = h
        .sw
        .store()
        .write_unclaimed_credential("secret-bytes", context(&[("reason", Some("alien".into()))]))
        .unwrap();
    assert_eq!(
        h.sw.store().read_unclaimed_credential(&id),
        ("secret-bytes".to_owned(), false)
    );
    let entries = h.sw.list_unclaimed_credentials();
    assert_eq!(entries[&id]["reason"], "alien");
    assert!(
        entries[&id]["createdAt"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
}

#[test]
fn orphaned_entry_file_still_listed() {
    let h = Harness::new();
    h.init();
    let id =
        h.sw.store()
            .write_unclaimed_credential("bytes", Map::new())
            .unwrap();
    std::fs::remove_file(h.sw.credentials_dir.join(".unclaimed-manifest.json")).unwrap();
    assert!(h.sw.list_unclaimed_credentials().contains_key(&id));
}
