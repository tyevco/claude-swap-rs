//! The switch transaction: whose bytes the live credential holds, the
//! locked backup and activation, direct activation and the rollbacks. Ports
//! `test_switcher.py`'s `TestProvenanceGuard`, `TestSelfSwitchProvenance`,
//! `TestPerformSwitchPostDisplay`, `TestDirectActivationPreservation`,
//! `TestSharedOAuthCredentialPreservation` (the switch cases),
//! `TestUuidConflictClassification`, `TestSwitchUnreadableBackup`,
//! `TestClaudeCodeLockCooperation` and `TestSwitchTransactionRollback`.
//!
//! Python replaces the credential and config stores with dictionaries; here
//! the real stores run on the sandboxed home, and the profile lookup is the
//! harness hook.

use serde_json::{Value, json};

use crate::Error;
use crate::claude_locks;
use crate::models::SwitchTransaction;
use crate::oauth::{Identity, credential_fingerprint};
use crate::pyjson;
use crate::switcher::testkit::*;
use crate::switcher::{Fault, Outgoing, Provenance, SwitchOp};

const E1: &str = "test@example.com";
const E2: &str = "account2@example.com";

fn a1_backup() -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {"accessToken": "sk-stored-1", "refreshToken": "rt-1"}}))
}

fn expired_2() -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {"accessToken": "sk-stale-2",
        "refreshToken": "rt-orig-2", "expiresAt": 0, "scopes": ["user:profile"]}}))
}

fn oauth(access: &str, refresh: Option<&str>, expires_at: i64) -> String {
    let mut blob = json!({"accessToken": access, "expiresAt": expires_at});
    if let Some(r) = refresh {
        blob["refreshToken"] = json!(r);
    }
    pyjson::dumps(&json!({"claudeAiOauth": blob}))
}

fn creds(access: &str, refresh: &str) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {"accessToken": access, "refreshToken": refresh}}))
}

/// `_setup_two_accounts`: slot 1 (`test@example.com`, live, backup
/// [`a1_backup`]) and slot 2 (an expired stored login), the live config
/// naming slot 1, and the live store holding `live`.
fn two(live: &str) -> Harness {
    two_with(live, |_| {})
}

fn two_with(live: &str, edit: impl FnOnce(&mut Value)) -> Harness {
    let h = Harness::new();
    h.on_profile(|_| None);
    let mut data = sample_sequence_data();
    data["accounts"]["1"]["email"] = json!(E1);
    edit(&mut data);
    h.write_sequence(&data);
    h.mock_claude_config();
    h.sw.write_account_credentials("1", E1, &a1_backup())
        .unwrap();
    h.sw.write_account_config(
        "1",
        E1,
        &pyjson::dumps(&json!({"oauthAccount": {"emailAddress": E1, "accountUuid": "uuid-1"}})),
    )
    .unwrap();
    h.sw.write_account_credentials("2", E2, &expired_2())
        .unwrap();
    h.sw.write_account_config(
        "2",
        E2,
        &pyjson::dumps(&json!({"oauthAccount": {"emailAddress": E2, "accountUuid": "uuid-2"}})),
    )
    .unwrap();
    for num in data["sequence"].as_array().unwrap() {
        let n = num.to_string();
        if n != "1" && n != "2" {
            let e = data["accounts"][&n]["email"].as_str().unwrap().to_owned();
            h.sw.write_account_config(
                &n,
                &e,
                &pyjson::dumps(&json!({"oauthAccount": {"emailAddress": e}})),
            )
            .unwrap();
        }
    }
    h.sw.write_credentials(live).unwrap();
    h
}

fn resolves_to(uuid: &str, email: Option<&str>, org: Option<&str>) -> Identity {
    Identity {
        uuid: uuid.into(),
        email: email.map(str::to_owned),
        organization_uuid: org.map(str::to_owned),
    }
}

/// `_run_switch`: switch to 2 quietly, the identity lookup answering
/// `resolver`.
fn run(h: &Harness, resolver: Option<Identity>) -> SwitchOp {
    try_run(h, resolver).unwrap()
}

fn try_run(h: &Harness, resolver: Option<Identity>) -> crate::Result<SwitchOp> {
    h.on_profile(move |_| resolver.clone());
    h.sw.perform_switch("2", false, false, None)
}

fn slot(h: &Harness, num: &str, email: &str) -> String {
    h.sw.read_account_credentials(num, email)
}

fn live(h: &Harness) -> String {
    h.sw.read_credentials().unwrap()
}

fn live_access(h: &Harness) -> String {
    let v: Value = serde_json::from_str(&live(h)).unwrap();
    v["claudeAiOauth"]["accessToken"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn stash_ids(h: &Harness) -> Vec<String> {
    let mut ids: Vec<String> = h.sw.list_unclaimed_credentials().keys().cloned().collect();
    ids.sort();
    ids
}

fn safety_copy(h: &Harness, id: &str) -> String {
    h.sw.store().read_unclaimed_credential(id).0
}

fn warned(op: &SwitchOp, needle: &str) -> bool {
    op.warnings.iter().any(|w| w.contains(needle))
}

// -- the normal-operation timeline --------------------------------------------

#[test]
fn byte_identical_live_skips_credential_backup() {
    let h = two(&a1_backup());
    let writes = std::sync::Arc::new(std::sync::Mutex::new(0));
    let w = writes.clone();
    h.inject(move |f| {
        if let Fault::WriteAccountCredentials {
            account_num: "1", ..
        } = f
        {
            *w.lock().unwrap() += 1;
        }
        Ok(())
    });
    let op = run(&h, None);
    assert_eq!(*writes.lock().unwrap(), 0, "no credential backup");
    assert!(op.warnings.is_empty());
    // The config backup was still refreshed from the live config.
    let cfg = h.sw.read_account_config("1", E1).unwrap();
    assert!(cfg.contains("test-uuid-1234"), "{cfg}");
}

#[test]
fn access_token_rotation_same_lineage_backs_up_without_a_lookup() {
    let rotated = pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "sk-fresh-1", "refreshToken": "rt-1", "expiresAt": 9}}));
    let h = two(&rotated);
    h.on_profile(|_| panic!("no lookup for a same-lineage rotation"));
    let op = h.sw.perform_switch("2", false, false, None).unwrap();
    assert_eq!(slot(&h, "1", E1), rotated);
    assert!(op.warnings.is_empty());
}

#[test]
fn full_rotation_resolved_to_outgoing_slot_backs_up() {
    let rotated = creds("sk-fresh-1", "rt-1-rotated");
    let h = two(&rotated);
    let op = run(&h, Some(resolves_to("uuid-1", Some(E1), Some(""))));
    assert_eq!(slot(&h, "1", E1), rotated);
    assert!(op.warnings.is_empty());
    assert!(stash_ids(&h).is_empty());
}

#[test]
fn resolution_backfills_empty_slot_uuid() {
    let h = two_with(&creds("sk-f", "rt-1-rotated"), |d| {
        d["accounts"]["1"]["uuid"] = json!("");
    });
    run(&h, Some(resolves_to("uuid-resolved", Some(E1), Some(""))));
    assert_eq!(h.record("1")["uuid"], "uuid-resolved");
}

// -- the fault-injection timeline ----------------------------------------------

#[test]
fn foreign_credential_preserved_never_backed_into_any_slot() {
    let foreign = creds("sk-2-rotated", "rt-2-rotated");
    let h = two(&foreign);
    let op = run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(slot(&h, "2", E2), expired_2());
    let ids = stash_ids(&h);
    assert_eq!(ids.len(), 1);
    assert_eq!(safety_copy(&h, &ids[0]), foreign);
    let entry = &h.sw.list_unclaimed_credentials()[&ids[0]];
    assert_eq!(entry["resolvedIdentity"]["uuid"], "uuid-2");
    assert_eq!(entry["reason"], "foreign");
    assert_eq!(entry["configSlot"], "1");
    assert!(
        op.warnings
            .iter()
            .any(|w| w.contains("ownership mismatch") && w.contains("Account-2"))
    );
    // The switch went ahead, onto the stored backup.
    assert_eq!(live_access(&h), "sk-stale-2");
}

#[test]
fn foreign_synced_lineage_warns_without_any_write() {
    let h = two(&expired_2());
    let op = run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(slot(&h, "2", E2), expired_2());
    assert!(stash_ids(&h).is_empty());
    assert!(warned(&op, "already matches Account-2"));
}

#[test]
fn unresolved_login_another_slot_holds_is_not_backed_up() {
    for access in ["sk-stale-2", "sk-fresher-2"] {
        let mut live: Value = serde_json::from_str(&expired_2()).unwrap();
        live["claudeAiOauth"]["accessToken"] = json!(access);
        let h = two(&pyjson::dumps(&live));
        let config_1_before = h.sw.read_account_config("1", E1).unwrap();
        assert_eq!(h.sw.current_account_number().unwrap().as_deref(), Some("1"));
        let result = h.sw.switch_to("2", true, false).unwrap().unwrap();
        assert_eq!(result["switched"], true);
        assert_eq!(slot(&h, "1", E1), a1_backup());
        assert_eq!(slot(&h, "2", E2), expired_2());
        // Slot 1's config backup was not rewritten from the live config.
        assert_eq!(h.sw.read_account_config("1", E1).unwrap(), config_1_before);
        assert!(stash_ids(&h).is_empty());
        assert!(result["warnings"].as_array().unwrap().iter().any(|w| {
            w.as_str().unwrap().contains("already matches Account-2")
                && w.as_str().unwrap().contains("Account-1")
        }));
        let activated: Value = serde_json::from_str(&self::live(&h)).unwrap();
        assert_eq!(activated["claudeAiOauth"]["refreshToken"], "rt-orig-2");
        assert_eq!(h.sw.current_account_number().unwrap().as_deref(), Some("2"));
    }
}

#[test]
fn partial_identity_login_another_slot_holds_is_not_backed_up() {
    let h = two(&expired_2());
    h.on_profile(|_| Some(resolves_to("uuid-nobody", None, None)));
    let result = h.sw.switch_to("2", true, false).unwrap().unwrap();
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert!(stash_ids(&h).is_empty());
    assert!(
        result["warnings"][0]
            .as_str()
            .unwrap()
            .contains("already matches Account-2")
    );
}

#[test]
fn resolved_owner_outranks_another_slots_stored_copy() {
    let h = two(&expired_2());
    h.on_profile(|_| Some(resolves_to("uuid-1", Some(E1), Some(""))));
    let result = h.sw.switch_to("2", true, false).unwrap().unwrap();
    assert_eq!(slot(&h, "1", E1), expired_2());
    assert_eq!(result["warnings"], json!([]));
}

fn add_third_slot(d: &mut Value) {
    d["accounts"]["3"] =
        json!({"email": "account3@example.com", "uuid": "uuid-3", "added": "2024-01-03T00:00:00Z"});
    d["sequence"] = json!([1, 2, 3]);
}

#[test]
fn rotation_under_a_stale_label_advances_the_owning_slot() {
    let successor = oauth("sk-3-new", Some("rt-3-new"), 2_000);
    let h = two_with(&successor, add_third_slot);
    let consumed = oauth("sk-3-old", Some("rt-3-old"), 1_000);
    h.sw.write_account_credentials("3", "account3@example.com", &consumed)
        .unwrap();
    let op = run(
        &h,
        Some(resolves_to(
            "uuid-3",
            Some("account3@example.com"),
            Some(""),
        )),
    );
    assert_eq!(slot(&h, "3", "account3@example.com"), successor);
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(slot(&h, "2", E2), expired_2());
    let ids = stash_ids(&h);
    assert_eq!(ids.len(), 1);
    assert_eq!(safety_copy(&h, &ids[0]), successor);
    assert!(warned(&op, "Account-3's backup was updated"));
}

#[test]
fn newer_foreign_generation_of_the_target_is_what_activates() {
    let successor = oauth("sk-2-new", Some("rt-2-new"), 2_000);
    let h = two(&successor);
    h.sw.write_account_credentials("2", E2, &oauth("sk-2-old", Some("rt-2-old"), 1_000))
        .unwrap();
    run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
    assert_eq!(slot(&h, "2", E2), successor);
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(live_access(&h), "sk-2-new");
}

#[test]
fn foreign_bytes_that_are_not_a_newer_full_pair_are_never_written() {
    for (refresh, exp, why) in [
        (Some("rt-2-other"), 1_000, "same issue time"),
        (Some("rt-2-other"), 500, "older generation"),
        (None, 2_000, "no refresh token"),
    ] {
        let live = oauth("sk-2-live", refresh, exp);
        let h = two(&live);
        let stored = oauth("sk-2-stored", Some("rt-2-stored"), 1_000);
        h.sw.write_account_credentials("2", E2, &stored).unwrap();
        let op = run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
        assert_eq!(slot(&h, "2", E2), stored, "{why}");
        assert_eq!(slot(&h, "1", E1), a1_backup());
        assert_eq!(stash_ids(&h).len(), 1);
        assert!(
            op.warnings
                .iter()
                .any(|w| w.contains("ownership mismatch") && w.contains("cswap login 2")),
            "{why}"
        );
    }
}

#[test]
fn stored_login_without_a_comparable_expiry_is_never_replaced() {
    for (stored_login, why) in [
        (
            json!({"accessToken": "sk-ant-oat01-setup", "scopes": ["user:inference"]}),
            "setup token",
        ),
        (
            json!({"accessToken": "sk-2-stored", "refreshToken": "rt-2-stored"}),
            "token pair without an expiry",
        ),
        (
            json!({"accessToken": "sk-2-stored", "refreshToken": "rt-2-stored", "expiresAt": "soon"}),
            "unreadable expiry",
        ),
    ] {
        let live = oauth("sk-2-live", Some("rt-2-live"), 2_000);
        let h = two(&live);
        let stored = pyjson::dumps(&json!({"claudeAiOauth": stored_login}));
        h.sw.write_account_credentials("2", E2, &stored).unwrap();
        let op = run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
        assert_eq!(slot(&h, "2", E2), stored, "{why}");
        let ids = stash_ids(&h);
        assert_eq!(safety_copy(&h, &ids[0]), live);
        assert!(warned(&op, "cswap login 2"), "{why}");
    }
}

#[test]
fn backup_holding_no_login_is_still_advanced() {
    let live = oauth("sk-2-live", Some("rt-2-live"), 2_000);
    let h = two(&live);
    h.sw.write_account_credentials(
        "2",
        E2,
        &pyjson::dumps(&json!({"mcpOAuth": {"some-server|abc123": {"serverName": "some-server"}}})),
    )
    .unwrap();
    run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
    assert_eq!(slot(&h, "2", E2), live);
}

#[test]
fn a_store_fault_during_the_rescue_keeps_the_safety_copy_and_switches() {
    let live = oauth("sk-2-new", Some("rt-2-new"), 2_000);
    let h = two(&live);
    let stored = oauth("sk-2-old", Some("rt-2-old"), 1_000);
    h.sw.write_account_credentials("2", E2, &stored).unwrap();
    h.inject(|f| match f {
        Fault::WriteAccountCredentials {
            account_num: "2", ..
        } => Err(injected("disk full")),
        _ => Ok(()),
    });
    let op = run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
    h.heal();
    assert_eq!(slot(&h, "2", E2), stored);
    assert_eq!(stash_ids(&h).len(), 1);
    assert!(warned(&op, "cswap login 2"));
    assert_eq!(live_access(&h), "sk-2-old");
}

#[test]
fn alien_credential_preserved_and_skipped() {
    let alien = creds("sk-x", "rt-x");
    let h = two(&alien);
    let op = run(
        &h,
        Some(resolves_to(
            "uuid-unmanaged",
            Some("elsewhere@example.com"),
            Some(""),
        )),
    );
    assert_eq!(slot(&h, "1", E1), a1_backup());
    let ids = stash_ids(&h);
    assert_eq!(ids.len(), 1);
    assert_eq!(safety_copy(&h, &ids[0]), alien);
    assert!(warned(&op, "does not match a managed account"));
}

#[test]
fn blank_stored_uuid_email_match_is_alien_not_foreign() {
    let h = two_with(&creds("sk-d", "rt-d"), |d| {
        d["accounts"]["2"]["uuid"] = json!("");
    });
    let op = run(&h, Some(resolves_to("uuid-2-real", Some(E2), Some(""))));
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(slot(&h, "2", E2), expired_2());
    assert_eq!(stash_ids(&h).len(), 1);
    assert!(warned(&op, "does not match a managed account"));
}

#[test]
fn partial_identity_uuid_only_matching_outgoing_slot_backs_up() {
    let rotated = creds("sk-f", "rt-1-rotated");
    let h = two(&rotated);
    let op = run(&h, Some(resolves_to("uuid-1", None, None)));
    assert_eq!(slot(&h, "1", E1), rotated);
    assert!(stash_ids(&h).is_empty());
    assert!(op.warnings.is_empty());
}

#[test]
fn partial_identity_uuid_match_with_slot_org_recorded() {
    let rotated = creds("sk-f", "rt-1-rotated");
    let h = two_with(&rotated, |d| {
        d["accounts"]["1"]["organizationUuid"] = json!("org-1");
    });
    let data = h.seq();
    let provenance = Provenance {
        live: Some(rotated.clone()),
        resolved: Some(resolves_to("uuid-1", None, None)),
    };
    assert_eq!(
        h.sw.classify_outgoing_credential("1", E1, &rotated, &provenance, &data),
        (Outgoing::OwnRotated, None)
    );
}

#[test]
fn partial_identity_matching_nothing_falls_open() {
    let mystery = creds("sk-x", "rt-x");
    let h = two(&mystery);
    let op = run(&h, Some(resolves_to("uuid-nobody", None, None)));
    assert_eq!(slot(&h, "1", E1), mystery);
    assert!(stash_ids(&h).is_empty());
    assert!(op.warnings.is_empty());
}

#[test]
fn foreign_attribution_survives_missing_email() {
    let h = two(&creds("sk-2-rotated", "rt-2-rotated"));
    let op = run(&h, Some(resolves_to("uuid-2", None, Some(""))));
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(slot(&h, "2", E2), expired_2());
    assert_eq!(stash_ids(&h).len(), 1);
    assert!(warned(&op, "Account-2"));
}

#[test]
fn unresolvable_mismatch_backs_up_pre_fix() {
    let mystery = creds("sk-x", "rt-x");
    let h = two(&mystery);
    let op = run(&h, None);
    assert_eq!(slot(&h, "1", E1), mystery);
    assert!(stash_ids(&h).is_empty());
    assert!(op.warnings.is_empty());
    assert_eq!(live_access(&h), "sk-stale-2");
}

#[test]
fn cached_foreign_verdict_survives_a_failed_switch_time_probe() {
    let foreign = creds("sk-foreign", "rt-foreign");
    let h = two(&foreign);
    h.sw.set_probe_verdict("1", E1, &credential_fingerprint(&foreign).unwrap(), false);
    let op = run(&h, None);
    assert_eq!(slot(&h, "1", E1), a1_backup());
    let stash = h.sw.list_unclaimed_credentials();
    assert_eq!(stash.len(), 1);
    assert_eq!(stash.values().next().unwrap()["reason"], "known-foreign");
    assert!(warned(&op, "previously identified"));
    assert_eq!(live_access(&h), "sk-stale-2");
}

#[test]
fn safety_copy_failure_aborts_before_live_overwrite() {
    let mystery = creds("sk-x", "rt-x");
    let h = two(&mystery);
    h.inject(|f| match f {
        Fault::WriteUnclaimed => Err(injected("disk full")),
        _ => Ok(()),
    });
    assert!(
        try_run(
            &h,
            Some(resolves_to(
                "uuid-unmanaged",
                Some("elsewhere@example.com"),
                Some("")
            )),
        )
        .is_err()
    );
    h.heal();
    assert_eq!(live(&h), mystery);
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(h.seq()["activeAccountNumber"], json!(1));
}

#[test]
fn wiped_live_credential_never_overwrites_a_token_bearing_backup() {
    let wiped = pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "", "refreshToken": "", "expiresAt": 1000,
        "scopes": ["user:profile"], "subscriptionType": "max"}}));
    let h = two(&wiped);
    let op = run(&h, None);
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(live_access(&h), "sk-stale-2");
    assert!(stash_ids(&h).is_empty());
    assert!(warned(&op, "cswap login 1"));
    assert!(warned(&op, "tokens were wiped"));
}

#[test]
fn wiped_live_matching_wiped_backup_stays_quiet() {
    let wiped = pyjson::dumps(
        &json!({"claudeAiOauth": {"accessToken": "", "refreshToken": "", "expiresAt": 1000}}),
    );
    let h = two(&wiped);
    h.sw.write_account_credentials("1", E1, &wiped).unwrap();
    let op = run(&h, None);
    assert_eq!(slot(&h, "1", E1), wiped);
    assert!(op.warnings.is_empty());
}

#[test]
fn oauth_absent_live_never_overwrites_a_token_bearing_backup() {
    let mcp_only = pyjson::dumps(&json!({"mcpOAuth": {
        "some-server|abc123": {"serverName": "some-server", "accessToken": ""}}}));
    let h = two(&mcp_only);
    let op = run(&h, None);
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(live_access(&h), "sk-stale-2");
    assert!(stash_ids(&h).is_empty());
    assert!(warned(&op, "cswap login 1"));
    assert!(warned(&op, "holds no Claude login"));
}

const STALE_LOGIN: &str =
    r#"{"claudeAiOauth": {"accessToken": "sk-other", "refreshToken": "rt-other"}}"#;

/// `_api_key_slot_one`: slot 1 is an API-key slot holding its key.
fn api_key_slot_one(live: &str) -> Harness {
    let h = two_with(live, |d| {
        d["accounts"]["1"]["kind"] = json!("api_key");
    });
    h.sw.write_account_credentials("1", E1, "sk-ant-api03-key")
        .unwrap();
    h
}

#[test]
fn mcp_only_live_never_overwrites_an_api_key_backup() {
    let mcp_only = pyjson::dumps(&json!({"mcpOAuth": {
        "some-server|abc123": {"serverName": "some-server", "accessToken": "mcp-token"}}}));
    let h = api_key_slot_one(&mcp_only);
    let op = run(&h, None);
    assert_eq!(slot(&h, "1", E1), "sk-ant-api03-key");
    assert!(stash_ids(&h).is_empty());
    assert!(op.warnings.is_empty());
    let live: Value = serde_json::from_str(&live(&h)).unwrap();
    assert_eq!(live["claudeAiOauth"]["accessToken"], "sk-stale-2");
    assert!(live["mcpOAuth"].get("some-server|abc123").is_some());
}

#[test]
fn api_key_slot_never_captures_an_unresolved_login() {
    let h = api_key_slot_one(STALE_LOGIN);
    let op = run(&h, None);
    assert_eq!(slot(&h, "1", E1), "sk-ant-api03-key");
    let ids = stash_ids(&h);
    assert_eq!(safety_copy(&h, &ids[0]), STALE_LOGIN);
    assert!(warned(&op, "instead of Account-1's API key"));
    assert_eq!(live_access(&h), "sk-stale-2");
}

#[test]
fn api_key_slot_keeps_the_ownership_verdict_for_a_resolved_login() {
    let h = api_key_slot_one(STALE_LOGIN);
    let op = run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
    assert_eq!(slot(&h, "1", E1), "sk-ant-api03-key");
    let ids = stash_ids(&h);
    assert_eq!(safety_copy(&h, &ids[0]), STALE_LOGIN);
    assert!(warned(&op, "ownership mismatch"));
}

#[test]
fn api_key_slot_still_lets_a_newer_foreign_login_reach_its_owner() {
    let successor = oauth("sk-2-new", Some("rt-2-new"), 2_000);
    let h = api_key_slot_one(&successor);
    h.sw.write_account_credentials("2", E2, &oauth("sk-2-old", Some("rt-2-old"), 1_000))
        .unwrap();
    run(&h, Some(resolves_to("uuid-2", Some(E2), Some(""))));
    assert_eq!(slot(&h, "1", E1), "sk-ant-api03-key");
    assert_eq!(slot(&h, "2", E2), successor);
    let ids = stash_ids(&h);
    assert_eq!(safety_copy(&h, &ids[0]), successor);
}

#[test]
fn oauth_slot_holding_a_key_still_captures_its_own_login() {
    let relogin = creds("sk-new-1", "rt-new-1");
    let h = two(&relogin);
    h.sw.write_account_credentials("1", E1, "sk-ant-api03-key")
        .unwrap();
    run(&h, Some(resolves_to("uuid-1", Some(E1), Some(""))));
    assert_eq!(slot(&h, "1", E1), relogin);
}

#[test]
fn moved_bytes_between_prefetch_and_lock_fall_to_unresolved() {
    let moved = creds("sk-m", "rt-m");
    let h = two(&moved);
    let provenance = Provenance {
        live: Some("something-else-entirely".into()),
        resolved: Some(resolves_to("uuid-2", Some(E2), Some(""))),
    };
    let op =
        h.sw.perform_switch("2", false, false, Some(provenance))
            .unwrap();
    assert_eq!(slot(&h, "1", E1), moved);
    assert!(stash_ids(&h).is_empty());
    assert!(op.warnings.is_empty());
}

#[test]
fn email_match_with_conflicting_uuid_is_not_the_slot() {
    // TestUuidConflictClassification: a recycled email under another uuid
    // is a different account.
    let h = two(&creds("sk-r", "rt-r"));
    let op = run(&h, Some(resolves_to("uuid-other", Some(E2), Some(""))));
    assert_eq!(slot(&h, "1", E1), a1_backup());
    assert_eq!(slot(&h, "2", E2), expired_2());
    assert!(warned(&op, "does not match a managed account"));
}

// -- self-switch provenance -----------------------------------------------------

#[test]
fn matching_self_switch_is_noop() {
    let h = two(&a1_backup());
    let result = h.sw.switch_to("1", true, false).unwrap().unwrap();
    assert_eq!(result["switched"], false);
    assert_eq!(result["reason"], "already-active");
}

#[test]
fn diverged_unresolvable_self_switch_noops_silently() {
    let diverged = creds("sk-1-new", "rt-1-rotated");
    let h = two(&diverged);
    let result = h.sw.switch_to("1", true, false).unwrap().unwrap();
    assert_eq!(result["switched"], false);
    assert_eq!(result["reason"], "already-active");
    assert_eq!(result["warnings"], json!([]));
    assert_eq!(live(&h), diverged);
    assert_eq!(slot(&h, "1", E1), a1_backup());
}

#[test]
fn diverged_resolved_self_switch_reconciles() {
    let rotated = creds("sk-1-new", "rt-1-rotated");
    let h = two(&rotated);
    h.on_profile(|_| Some(resolves_to("uuid-1", Some(E1), Some(""))));
    let result = h.sw.switch_to("1", true, false).unwrap().unwrap();
    assert_eq!(slot(&h, "1", E1), rotated);
    assert_eq!(result["to"]["number"], 1);
    assert_eq!(result["switched"], false);
}

// -- the post-switch display and the transaction ----------------------------------

#[test]
fn switch_refuses_to_overwrite_backup_with_empty_current_creds() {
    let h = two("");
    let err = h.sw.perform_switch("2", true, false, None).unwrap_err();
    assert!(matches!(err, Error::CredentialRead(_)), "{err}");
    assert_eq!(slot(&h, "1", E1), a1_backup());
}

#[test]
fn an_unreadable_live_config_aborts_before_any_write() {
    // The live identity is read from ~/.claude.json, so its absence routes
    // to direct activation; a config that vanishes between the identity read
    // and the snapshot is the error case. Model it by making it unreadable.
    let h = two(&a1_backup());
    std::fs::remove_file(h.home.join(".claude.json")).unwrap();
    std::fs::create_dir(h.home.join(".claude.json")).unwrap();
    assert!(h.sw.perform_switch("2", false, false, None).is_err());
    assert_eq!(slot(&h, "1", E1), a1_backup());
}

#[test]
fn switch_prints_and_runs_the_post_switch_list() {
    let h = two(&creds("sk-live-1", "rt-live-1"));
    h.usage_returns(crate::oauth::UsageOutcome {
        error: Some("http-500".into()),
        ..Default::default()
    });
    h.sw.perform_switch("2", true, false, None).unwrap();
    assert_eq!(h.seq()["activeAccountNumber"], json!(2));
    let out = h.stdout();
    assert!(out.contains("Switched to Account-2 (account2@example.com)"));
    assert!(out.contains("Accounts:"));
    assert!(out.contains("no restart needed"));
}

#[test]
fn switch_followup_macos_and_elsewhere() {
    let h = Harness::on(crate::Platform::MacOs);
    h.sw.print_switch_followup();
    let out = h.stdout();
    assert!(out.contains("apply immediately") && out.contains("30 seconds"));
    assert!(!out.contains("no restart needed"));
    let h = Harness::new();
    h.sw.print_switch_followup();
    assert!(h.stdout().contains("no restart needed"));
}

#[test]
fn switch_with_unset_active_account_does_not_write_none_backup() {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.mock_claude_config();
    h.write_sequence(&json!({
        "activeAccountNumber": null, "lastUpdated": "2024-01-01T00:00:00Z", "sequence": [1],
        "accounts": {"1": {"email": "target@example.com", "uuid": "", "organizationUuid": "",
            "organizationName": "", "added": "2024-01-01T00:00:00Z"}},
    }));
    h.sw.write_account_credentials(
        "1",
        "target@example.com",
        &pyjson::dumps(&json!({"claudeAiOauth": {"accessToken": "target-token",
            "refreshToken": null, "expiresAt": null, "scopes": ["user:inference"]}})),
    )
    .unwrap();
    h.sw.write_account_config(
        "1",
        "target@example.com",
        &pyjson::dumps(
            &json!({"oauthAccount": {"emailAddress": "target@example.com",
            "accountUuid": "", "organizationUuid": null, "organizationName": null}}),
        ),
    )
    .unwrap();
    h.sw.write_credentials(&creds("existing-live-token", "existing-refresh"))
        .unwrap();
    h.sw.perform_switch("1", false, false, None).unwrap();
    let names: Vec<String> = std::fs::read_dir(&h.sw.credentials_dir)
        .unwrap()
        .chain(std::fs::read_dir(&h.sw.configs_dir).unwrap())
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.contains("-None-")), "{names:?}");
    assert_eq!(live_access(&h), "target-token");
    assert_eq!(h.seq()["activeAccountNumber"], json!(1));
}

#[test]
fn switch_uses_live_identity_for_current_backup_slot() {
    let h = Harness::new();
    std::fs::write(
        h.home.join(".claude.json"),
        pyjson::dumps(&json!({"oauthAccount": {"emailAddress": "four@example.com",
            "accountUuid": "", "organizationUuid": null, "organizationName": null}})),
    )
    .unwrap();
    h.write_sequence(&json!({
        "activeAccountNumber": 3, "lastUpdated": "2024-01-01T00:00:00Z", "sequence": [3, 4],
        "accounts": {
            "3": {"email": "three@example.com", "uuid": "", "organizationUuid": "",
                "organizationName": "", "added": "2024-01-01T00:00:00Z"},
            "4": {"email": "four@example.com", "uuid": "", "organizationUuid": "",
                "organizationName": "", "added": "2024-01-01T00:00:00Z"},
        },
    }));
    h.sw.write_account_credentials(
        "3",
        "three@example.com",
        &creds("target-token", "target-refresh"),
    )
    .unwrap();
    h.sw.write_account_config(
        "3",
        "three@example.com",
        &pyjson::dumps(&json!({"oauthAccount": {"emailAddress": "three@example.com"}})),
    )
    .unwrap();
    h.sw.write_account_credentials("4", "four@example.com", "old-four-backup")
        .unwrap();
    h.sw.write_account_config("4", "four@example.com", "old-four-config")
        .unwrap();
    let live_four = creds("four-live-token", "four-live-refresh");
    h.sw.write_credentials(&live_four).unwrap();
    h.on_profile(|_| Some(resolves_to("", Some("four@example.com"), Some(""))));
    h.sw.perform_switch("3", false, false, None).unwrap();
    assert_eq!(slot(&h, "4", "four@example.com"), live_four);
    assert_eq!(
        slot(&h, "3", "three@example.com"),
        creds("target-token", "target-refresh")
    );
    assert_ne!(
        h.sw.read_account_config("4", "four@example.com").unwrap(),
        "old-four-config"
    );
    assert_eq!(live_access(&h), "target-token");
}

#[test]
fn a_failed_live_config_write_rolls_the_credential_back() {
    let live_before = creds("sk-live-1", "rt-live-1");
    let h = two(&live_before);
    let config = h.home.join(".claude.json");
    let config_before = std::fs::read_to_string(&config).unwrap();
    h.inject(move |f| match f {
        Fault::WriteJson { path } if path == config => Err(injected("disk full")),
        _ => Ok(()),
    });
    let err = h.sw.perform_switch("2", false, false, None).unwrap_err();
    h.heal();
    assert!(
        matches!(&err, Error::Switch(m) if m.starts_with("Switch failed and was rolled back") && m.contains("disk full")),
        "{err}"
    );
    assert_eq!(live(&h), live_before);
    assert_eq!(
        std::fs::read_to_string(h.home.join(".claude.json")).unwrap(),
        config_before
    );
    assert_eq!(h.seq()["activeAccountNumber"], json!(1));
}

#[test]
fn a_failed_roster_write_rolls_back_the_live_credential_and_config() {
    let live_before = creds("sk-live-1", "rt-live-1");
    let h = two(&live_before);
    let config_before = std::fs::read_to_string(h.home.join(".claude.json")).unwrap();
    let seq = h.sw.sequence_file.clone();
    let mut failed = false;
    h.inject(move |f| match f {
        Fault::WriteJson { path } if path == seq && !failed => {
            failed = true;
            Err(injected("disk full"))
        }
        _ => Ok(()),
    });
    let err = h.sw.perform_switch("2", false, false, None).unwrap_err();
    h.heal();
    assert!(
        matches!(&err, Error::Switch(m) if m.contains("rolled back")),
        "{err}"
    );
    assert_eq!(live(&h), live_before);
    assert_eq!(
        std::fs::read_to_string(h.home.join(".claude.json")).unwrap(),
        config_before
    );
    assert_eq!(h.seq()["activeAccountNumber"], json!(1));
}

#[test]
fn a_failure_before_any_live_write_is_returned_unwrapped() {
    let h = two(&creds("sk-live-1", "rt-live-1"));
    h.inject(|f| match f {
        Fault::WriteCredentials => Err(injected("busy")),
        _ => Ok(()),
    });
    let err = h.sw.perform_switch("2", false, false, None).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err}");
}

#[test]
fn switch_holds_both_claude_code_locks_at_write_time() {
    let h = two(&creds("sk-live-1", "rt-live-1"));
    let env = h.env.clone();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let s = seen.clone();
    h.inject(move |f| {
        if let Fault::WriteCredentials = f {
            s.lock().unwrap().push((
                claude_locks::credentials_lock_dir(&env).exists(),
                claude_locks::config_lock_dir(&env).exists(),
            ));
        }
        Ok(())
    });
    h.sw.perform_switch("2", false, false, None).unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![(true, true)]);
    assert!(
        !claude_locks::credentials_lock_dir(&h.env).exists(),
        "released"
    );
}

#[test]
fn a_held_account_lock_fails_before_any_mutation() {
    let live_before = creds("sk-live-1", "rt-live-1");
    let h = two(&live_before);
    h.inject(|f| match f {
        Fault::AccountLock => Err(Error::Lock("held (injected)".into())),
        _ => Ok(()),
    });
    assert!(matches!(
        h.sw.perform_switch("2", false, false, None).unwrap_err(),
        Error::Lock(_)
    ));
    h.heal();
    assert_eq!(live(&h), live_before);
    assert_eq!(slot(&h, "1", E1), a1_backup());
}

// -- unreadable target backups ------------------------------------------------------

#[test]
fn switch_to_unreadable_backup_says_keychain() {
    let h = two(&creds("sk-live-1", "rt-live-1"));
    h.inject(|f| match f {
        Fault::ReadAccountCredentialsEx { account_num: "2" } => Err(injected("locked")),
        _ => Ok(()),
    });
    let err = h.sw.switch_to("2", false, false).unwrap_err();
    assert!(
        matches!(&err, Error::Switch(m) if m.contains("unreadable right now") && m.contains("do not re-add")),
        "{err}"
    );
    // Direct activation reads the same way.
    let err = h.sw.switch_to("2", false, true).unwrap_err();
    assert!(
        matches!(&err, Error::Switch(m) if m.contains("unreadable right now")),
        "{err}"
    );
}

// -- direct activation ----------------------------------------------------------------

/// `TestDirectActivationPreservation._setup`: slot 1 only, no tracked
/// active slot, an unmanaged live login.
fn untracked(identity: Option<&str>) -> (Harness, String) {
    let h = Harness::new();
    h.on_profile(|_| None);
    if let Some(email) = identity {
        std::fs::write(
            h.home.join(".claude.json"),
            pyjson::dumps(
                &json!({"oauthAccount": {"emailAddress": email, "accountUuid": "",
                "organizationUuid": null, "organizationName": null}}),
            ),
        )
        .unwrap();
    }
    h.write_sequence(&json!({
        "activeAccountNumber": null, "lastUpdated": "2024-01-01T00:00:00Z", "sequence": [1],
        "accounts": {"1": {"email": "one@example.com", "uuid": "uuid-one", "organizationUuid": "",
            "organizationName": "", "added": "2024-01-01T00:00:00Z"}},
    }));
    h.sw.write_account_credentials("1", "one@example.com", &creds("sk-one", "rt-one"))
        .unwrap();
    h.sw.write_account_config(
        "1",
        "one@example.com",
        &pyjson::dumps(
            &json!({"oauthAccount": {"emailAddress": "one@example.com", "accountUuid": "uuid-one"}}),
        ),
    )
    .unwrap();
    let unmanaged = creds("sk-unmanaged", "rt-unmanaged");
    std::fs::write(h.home.join(".claude").join(".credentials.json"), &unmanaged).unwrap();
    (h, unmanaged)
}

fn creds_file(h: &Harness) -> String {
    std::fs::read_to_string(h.home.join(".claude").join(".credentials.json")).unwrap()
}

#[test]
fn unmanaged_live_login_stashed_before_activation() {
    let (h, unmanaged) = untracked(Some("untracked@example.com"));
    let op = h.sw.perform_switch("1", false, false, None).unwrap();
    assert_eq!(
        op.from,
        json!({"number": null, "email": "untracked@example.com"})
    );
    let stash = h.sw.list_unclaimed_credentials();
    assert_eq!(stash.len(), 1);
    let (id, entry) = stash.iter().next().unwrap();
    assert_eq!(safety_copy(&h, id), unmanaged);
    assert_eq!(entry["reason"], "displaced-live-login");
    assert_eq!(entry["configSlot"], "unmanaged");
}

#[test]
fn stash_failure_aborts_direct_activation() {
    let (h, unmanaged) = untracked(Some("untracked@example.com"));
    h.inject(|f| match f {
        Fault::WriteUnclaimed => Err(injected("disk full")),
        _ => Ok(()),
    });
    let err = h.sw.perform_switch("1", false, false, None).unwrap_err();
    assert!(
        matches!(&err, Error::Switch(m) if m.contains("preserve the live credential")),
        "{err}"
    );
    assert_eq!(creds_file(&h), unmanaged);
}

#[test]
fn force_proceeds_with_warning_when_stash_fails() {
    let (h, _) = untracked(Some("untracked@example.com"));
    h.inject(|f| match f {
        Fault::WriteUnclaimed => Err(injected("disk full")),
        _ => Ok(()),
    });
    let op = h.sw.perform_switch("1", false, true, None).unwrap();
    assert!(warned(&op, "--force"));
    let live: Value = serde_json::from_str(&creds_file(&h)).unwrap();
    assert_eq!(live["claudeAiOauth"]["accessToken"], "sk-one");
}

#[test]
fn orphaned_live_login_without_config_identity_is_stashed() {
    let (h, orphaned) = untracked(None);
    let op = h.sw.perform_switch("1", false, false, None).unwrap();
    assert_eq!(op.from, Value::Null);
    let stash = h.sw.list_unclaimed_credentials();
    assert_eq!(stash.len(), 1);
    let (id, entry) = stash.iter().next().unwrap();
    assert_eq!(safety_copy(&h, id), orphaned);
    assert_eq!(entry["reason"], "displaced-live-login");
    let live: Value = serde_json::from_str(&creds_file(&h)).unwrap();
    assert_eq!(live["claudeAiOauth"]["accessToken"], "sk-one");
    // With no config at all, the target's whole backup config is written.
    let cfg: Value =
        serde_json::from_str(&std::fs::read_to_string(h.home.join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(cfg["oauthAccount"]["emailAddress"], "one@example.com");
}

#[cfg(unix)]
#[test]
fn unreadable_live_credentials_without_config_identity_abort() {
    use std::os::unix::fs::PermissionsExt;
    let (h, orphaned) = untracked(None);
    let file = h.home.join(".claude").join(".credentials.json");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_ok() {
        return; // running as root: the mode does not stop a read
    }
    let err = h.sw.perform_switch("1", false, false, None).unwrap_err();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        matches!(&err, Error::CredentialRead(m) if m.contains("snapshot")),
        "{err}"
    );
    assert_eq!(creds_file(&h), orphaned);
}

#[test]
fn mid_failure_restores_identityless_config() {
    let (h, orphaned) = untracked(None);
    let config = h.home.join(".claude.json");
    let original = pyjson::dumps(&json!({"projects": {"/home/x": {"history": []}}}));
    std::fs::write(&config, &original).unwrap();
    let seq = h.sw.sequence_file.clone();
    h.inject(move |f| match f {
        Fault::WriteJson { path } if path == seq => Err(injected("disk full")),
        _ => Ok(()),
    });
    let err = h.sw.perform_switch("1", false, false, None).unwrap_err();
    assert!(err.to_string().contains("disk full"));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
    assert_eq!(creds_file(&h), orphaned);
}

#[test]
fn a_torn_live_config_is_salvaged_and_replaced_on_direct_activation() {
    let (h, _) = untracked(None);
    let config = h.home.join(".claude.json");
    std::fs::write(&config, "{not json").unwrap();
    let op = h.sw.perform_switch("1", false, false, None).unwrap();
    assert!(warned(&op, "could not be parsed"));
    let salvaged: Vec<_> = std::fs::read_dir(&h.home)
        .unwrap()
        .filter_map(|e| {
            let n = e.unwrap().file_name().to_string_lossy().into_owned();
            n.starts_with(".claude.json.unreadable-").then_some(n)
        })
        .collect();
    assert_eq!(salvaged.len(), 1);
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(cfg["oauthAccount"]["emailAddress"], "one@example.com");
}

// -- shared OAuth state ------------------------------------------------------------------

#[test]
fn normal_switch_preserves_live_shared_state() {
    let live = pyjson::dumps(&json!({
        "claudeAiOauth": {"accessToken": "sk-live-1", "refreshToken": "rt-live-1"},
        "mcpOAuth": {"srv|1": {"accessToken": "mcp-live"}},
    }));
    let h = two(&live);
    h.sw.write_account_credentials(
        "2",
        E2,
        &pyjson::dumps(&json!({
            "claudeAiOauth": {"accessToken": "sk-2", "refreshToken": "rt-2"},
            "mcpOAuth": {"srv|1": {"accessToken": "mcp-stale"}},
        })),
    )
    .unwrap();
    run(&h, None);
    let now: Value = serde_json::from_str(&self::live(&h)).unwrap();
    assert_eq!(now["claudeAiOauth"]["accessToken"], "sk-2");
    assert_eq!(now["mcpOAuth"]["srv|1"]["accessToken"], "mcp-live");
}

#[test]
fn direct_activation_preserves_live_shared_state() {
    let (h, _) = untracked(Some("untracked@example.com"));
    std::fs::write(
        h.home.join(".claude").join(".credentials.json"),
        pyjson::dumps(&json!({
            "claudeAiOauth": {"accessToken": "sk-unmanaged", "refreshToken": "rt-u"},
            "mcpOAuth": {"srv|1": {"accessToken": "mcp-live"}},
        })),
    )
    .unwrap();
    h.sw.perform_switch("1", false, false, None).unwrap();
    let now: Value = serde_json::from_str(&creds_file(&h)).unwrap();
    assert_eq!(now["claudeAiOauth"]["accessToken"], "sk-one");
    assert_eq!(now["mcpOAuth"]["srv|1"]["accessToken"], "mcp-live");
}

// -- the transaction's rollback ------------------------------------------------------------

fn transaction(h: &Harness, original: &str) -> SwitchTransaction {
    let config_path = h.home.join(".claude.json");
    std::fs::write(&config_path, original).unwrap();
    let mut tx = SwitchTransaction {
        original_credentials: String::new(),
        original_config: original.into(),
        original_account_num: "1".into(),
        original_email: "a@example.com".into(),
        config_path,
        completed_steps: Vec::new(),
    };
    tx.record_step("config_written");
    tx
}

#[test]
fn config_restore_is_published_by_rename() {
    let h = Harness::new();
    let original = pyjson::dumps(&json!({"oauthAccount": {"emailAddress": "a@example.com"}}));
    let tx = transaction(&h, &original);
    std::fs::write(&tx.config_path, "{}").unwrap();
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&tx.config_path).unwrap().ino()
    };
    assert!(h.sw.rollback_switch(&tx));
    assert_eq!(std::fs::read_to_string(&tx.config_path).unwrap(), original);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(&tx.config_path).unwrap();
        assert_ne!(meta.ino(), ino);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }
}

#[cfg(unix)]
#[test]
fn failed_config_restore_leaves_the_file_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new();
    let original = pyjson::dumps(&json!({"oauthAccount": {"emailAddress": "a@example.com"}}));
    let tx = transaction(&h, &original);
    std::fs::write(&tx.config_path, r#"{"half": "written"}"#).unwrap();
    // A directory that refuses the temp file: the publish cannot happen.
    std::fs::set_permissions(&h.home, std::fs::Permissions::from_mode(0o500)).unwrap();
    let probe = h.home.join(".probe");
    let writable = std::fs::write(&probe, "").is_ok();
    let ok = h.sw.rollback_switch(&tx);
    std::fs::set_permissions(&h.home, std::fs::Permissions::from_mode(0o700)).unwrap();
    if writable {
        return; // running as root
    }
    assert!(!ok);
    assert_eq!(
        std::fs::read_to_string(&tx.config_path).unwrap(),
        r#"{"half": "written"}"#
    );
}

#[test]
fn rollback_undoes_every_step_newest_first() {
    let h = two(&creds("sk-new", "rt-new"));
    let mut data = h.seq();
    data.insert("activeAccountNumber".into(), json!(2));
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    let original_creds = creds("sk-old", "rt-old");
    let mut tx = transaction(
        &h,
        r#"{"oauthAccount": {"emailAddress": "test@example.com"}}"#,
    );
    tx.original_credentials = original_creds.clone();
    tx.completed_steps = vec![
        "credentials_written".into(),
        "config_written".into(),
        "sequence_updated".into(),
    ];
    assert!(h.sw.rollback_switch(&tx));
    assert_eq!(live(&h), original_creds);
    assert_eq!(h.seq()["activeAccountNumber"], json!(1));
}
