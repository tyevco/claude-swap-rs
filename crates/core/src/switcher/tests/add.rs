//! Adding and removing accounts. Ports `test_switcher.py`'s
//! `TestAddAccountRefresh`, `TestAddAccountOrgFields`, `TestAddAccountSlot`,
//! `TestAddAccountFromToken`, `TestAddAccountAlias`,
//! `TestRemoveAccountPrunesMappings`, `TestDeadTokenQuarantine`'s
//! `test_readd_clears_quarantine`, `test_api_key_accounts.py`'s
//! `TestAddTokenApiKey`, `TestCrossKindCollision` and `TestAddAccountGuard`,
//! and the add-path cases of `test_add_account_identity.py`. Python patches
//! `_read_active_credentials`; here [`Harness::active_reads`] serves the live
//! credential.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::credentials::ActiveCredentials;
use crate::mappings::MappingStore;
use crate::oauth::Identity;
use crate::switcher::testkit::*;
use crate::usage_store::{FetchRecord, Identities};
use crate::{Error, pyjson};

fn live(value: &str) -> ActiveCredentials {
    ActiveCredentials {
        value: Some(value.to_owned()),
        keychain_unavailable: false,
        degraded: false,
    }
}

fn tok(token: &str) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {"accessToken": token}}))
}

/// `TestAddAccountSlot._make_switcher`: Claude Code logged in as `email`.
fn logged_in(h: &Harness, email: &str, org: &str, org_name: &str) {
    std::fs::write(
        h.home.join(".claude.json"),
        pyjson::dumps(&json!({"oauthAccount": {
            "emailAddress": email, "accountUuid": format!("uuid-{email}"),
            "organizationUuid": org, "organizationName": org_name}})),
    )
    .unwrap();
    h.sw.setup_directories().unwrap();
    h.sw.init_sequence_file().unwrap();
}

fn harness() -> Harness {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.active_reads(live(&tok("tok")));
    h
}

/// Strike `num` dead in the usage store, bound to `creds`.
fn strike(h: &Harness, num: &str, email: &str, org: &str, creds: &str) {
    let ids: Identities = [(num.to_owned(), (email.to_owned(), org.to_owned()))].into();
    let claims =
        h.sw.usage_store()
            .reserve(&[num], &ids, false, false, &[] as &[&str])
            .unwrap();
    let rec = FetchRecord {
        error: Some("invalid_grant".into()),
        struck_fp: crate::oauth::credential_fingerprint(creds),
        ..Default::default()
    };
    let outcomes: BTreeMap<String, FetchRecord> = [(num.to_owned(), rec)].into();
    h.sw.usage_store()
        .record(&outcomes, &ids, Some(&claims), None)
        .unwrap();
}

#[test]
fn readd_existing_account_updates_credentials() {
    let h = harness();
    h.mock_claude_config();
    h.init();
    h.active_reads(live(&tok("old-token")));
    h.sw.add_account(None, false, None).unwrap();
    assert_eq!(h.seq()["accounts"].as_object().unwrap().len(), 1);
    assert_eq!(h.record("1")["email"], "test@example.com");
    h.stdout();

    h.active_reads(live(&tok("new-token")));
    h.sw.add_account(None, false, None).unwrap();
    assert_eq!(h.seq()["accounts"].as_object().unwrap().len(), 1);
    assert_eq!(h.seq()["sequence"], json!([1]));
    assert!(h.stdout().contains("Updated credentials"));
    assert!(
        h.sw.read_account_credentials("1", "test@example.com")
            .contains("new-token")
    );
}

#[test]
fn readd_clears_quarantine() {
    let h = harness();
    h.mock_claude_config();
    h.init();
    h.sw.add_account(None, false, None).unwrap();
    let stored = h.sw.read_account_credentials("1", "test@example.com");
    strike(&h, "1", "test@example.com", "", &stored);
    let ids: Identities = [("1".into(), ("test@example.com".into(), String::new()))].into();
    assert_eq!(
        h.sw.usage_store().entries::<&str>(&ids, &[])["1"].auth_dead_strikes,
        1
    );

    h.sw.add_account(None, false, None).unwrap();
    assert_eq!(
        h.sw.usage_store().entries::<&str>(&ids, &[])["1"].auth_dead_strikes,
        0
    );
}

#[test]
fn add_without_a_live_login_is_refused() {
    let h = harness();
    let err = h.sw.add_account(None, false, None).unwrap_err();
    assert!(matches!(err, Error::Config(m) if m.contains("No active Claude account")));
}

#[test]
fn add_refuses_a_live_api_key() {
    let h = harness();
    h.mock_claude_config();
    h.active_reads(live("sk-ant-api03-abcdefghijklmnopqrstuvwxyz"));
    let err = h.sw.add_account(None, false, None).unwrap_err();
    assert!(matches!(err, Error::Validation(m) if m.contains("add-token")));
    assert!(h.seq()["accounts"].as_object().unwrap().is_empty());
}

#[test]
fn add_refuses_an_unreadable_or_empty_credential() {
    let h = harness();
    h.mock_claude_config();
    h.active_reads(live(""));
    let err = h.sw.add_account(None, false, None).unwrap_err();
    assert!(matches!(err, Error::CredentialRead(m) if m.contains("No credentials")));
}

#[test]
fn add_refuses_a_credential_whose_owner_is_a_different_account() {
    let h = harness();
    h.mock_claude_config();
    h.on_profile(|_| {
        Some(Identity {
            uuid: "someone-else".into(),
            email: Some("other@example.com".into()),
            organization_uuid: Some(String::new()),
        })
    });
    assert!(h.sw.add_account(None, false, None).is_err());
    assert!(h.seq()["accounts"].as_object().unwrap().is_empty());
}

#[test]
fn add_allows_the_same_email_in_another_org_and_stores_the_org() {
    let h = harness();
    logged_in(&h, "user@example.com", "", "");
    h.sw.add_account(None, false, None).unwrap();
    logged_in(&h, "user@example.com", "org-1", "Acme Corp");
    h.sw.add_account(None, false, None).unwrap();
    let seq = h.seq();
    assert_eq!(seq["accounts"].as_object().unwrap().len(), 2);
    assert_eq!(h.record("2")["organizationUuid"], "org-1");
    assert_eq!(h.record("2")["organizationName"], "Acme Corp");
    assert_eq!(seq["activeAccountNumber"], 2);

    // The true duplicate refreshes in place.
    h.sw.add_account(None, false, None).unwrap();
    assert_eq!(h.seq()["accounts"].as_object().unwrap().len(), 2);
}

#[test]
fn add_to_specific_empty_slot() {
    let h = harness();
    logged_in(&h, "test@example.com", "", "");
    h.sw.add_account(Some(5), false, None).unwrap();
    let seq = h.seq();
    assert_eq!(seq["accounts"]["5"]["email"], "test@example.com");
    assert_eq!(seq["activeAccountNumber"], 5);
    assert_eq!(seq["sequence"], json!([5]));
    assert!(h.stdout().contains("Added"));
}

#[test]
fn slot_occupied_cancel() {
    let h = harness();
    logged_in(&h, "a@example.com", "", "");
    h.sw.add_account(Some(3), false, None).unwrap();
    logged_in(&h, "b@example.com", "", "");
    h.input().push("n");
    h.sw.add_account(Some(3), false, None).unwrap();
    assert_eq!(h.record("3")["email"], "a@example.com");
    assert!(h.stdout().contains("Cancelled"));
}

#[test]
fn slot_occupied_end_of_input_cancels() {
    let h = harness();
    logged_in(&h, "a@example.com", "", "");
    h.sw.add_account(Some(3), false, None).unwrap();
    logged_in(&h, "b@example.com", "", "");
    h.sw.add_account(Some(3), false, None).unwrap();
    assert_eq!(h.record("3")["email"], "a@example.com");
}

#[test]
fn slot_occupied_overwrite_prunes_the_displaced_mappings() {
    let h = harness();
    logged_in(&h, "a@example.com", "", "");
    h.sw.add_account(Some(3), false, None).unwrap();
    let store = MappingStore::new(h.env.clone(), &h.sw.backup_dir);
    store
        .set(&h.home.join("proj"), "a@example.com", "")
        .unwrap();
    logged_in(&h, "b@example.com", "", "");
    h.input().push("y");
    h.sw.add_account(Some(3), false, None).unwrap();
    let seq = h.seq();
    assert_eq!(seq["accounts"]["3"]["email"], "b@example.com");
    assert_eq!(seq["accounts"].as_object().unwrap().len(), 1);
    assert!(store.load().is_empty());
}

#[test]
fn migrate_account_to_a_different_slot_keeps_settings_and_mappings() {
    let h = harness();
    logged_in(&h, "test@example.com", "", "");
    h.sw.add_account(Some(1), false, Some("work")).unwrap();
    h.sw.set_account_disabled("1", true).unwrap();
    h.sw.set_account_fallback("1", true).unwrap();
    let store = MappingStore::new(h.env.clone(), &h.sw.backup_dir);
    store
        .set(&h.home.join("proj"), "test@example.com", "")
        .unwrap();
    h.stdout();
    h.sw.add_account(Some(4), false, None).unwrap();
    let seq = h.seq();
    assert!(seq["accounts"].get("1").is_none());
    assert_eq!(seq["sequence"], json!([4]));
    let rec = h.record("4");
    assert_eq!(rec["alias"], "work");
    assert_eq!(rec["disabled"], true);
    assert_eq!(rec["fallback"], true);
    assert!(h.stdout().contains("Moved from slot 1 → 4"));
    assert_eq!(store.load().len(), 1);
    assert_eq!(h.sw.read_account_credentials("1", "test@example.com"), "");
}

#[test]
fn migrate_with_occupied_target_cancel_preserves_old_slot() {
    let h = harness();
    logged_in(&h, "b@example.com", "", "");
    h.sw.add_account(Some(2), false, None).unwrap();
    logged_in(&h, "a@example.com", "", "");
    h.sw.add_account(Some(1), false, None).unwrap();
    h.input().push("n");
    h.sw.add_account(Some(2), false, None).unwrap();
    assert_eq!(h.record("1")["email"], "a@example.com");
    assert_eq!(h.record("2")["email"], "b@example.com");
}

#[test]
fn slot_must_be_positive() {
    let h = harness();
    logged_in(&h, "test@example.com", "", "");
    let err = h.sw.add_account(Some(0), false, None).unwrap_err();
    assert!(matches!(err, Error::Config(m) if m.contains(">= 1")));
}

#[test]
fn sequence_stays_sorted() {
    let h = harness();
    for (email, slot) in [("a@x.com", 5), ("b@x.com", 2), ("c@x.com", 9)] {
        logged_in(&h, email, "", "");
        h.sw.add_account(Some(slot), false, None).unwrap();
    }
    assert_eq!(h.seq()["sequence"], json!([2, 5, 9]));
}

#[test]
fn a_displaced_account_does_not_hand_its_settings_on() {
    let h = harness();
    logged_in(&h, "a@example.com", "", "");
    h.sw.add_account(Some(3), false, Some("old")).unwrap();
    h.sw.set_account_disabled("3", true).unwrap();
    logged_in(&h, "b@example.com", "", "");
    h.sw.add_account(Some(3), true, None).unwrap();
    let rec = h.record("3");
    assert_eq!(rec["email"], "b@example.com");
    assert!(rec.get("alias").is_none() && rec.get("disabled").is_none());
}

#[test]
fn add_account_sets_alias_and_refresh_applies_a_new_one() {
    let h = harness();
    h.mock_claude_config();
    h.sw.add_account(None, false, Some("Work")).unwrap();
    assert_eq!(h.record("1")["alias"], "work");
    h.sw.add_account(None, false, None).unwrap();
    assert_eq!(h.record("1")["alias"], "work");
    h.sw.add_account(None, false, Some("main")).unwrap();
    assert_eq!(h.record("1")["alias"], "main");
}

#[test]
fn add_account_duplicate_alias_raises() {
    let h = harness();
    logged_in(&h, "a@example.com", "", "");
    h.sw.add_account(None, false, Some("work")).unwrap();
    logged_in(&h, "b@example.com", "", "");
    let err = h.sw.add_account(None, false, Some("work")).unwrap_err();
    assert!(matches!(err, Error::Validation(m) if m.contains("already used by account 1")));
    assert_eq!(h.seq()["accounts"].as_object().unwrap().len(), 1);
}

#[test]
fn a_login_landing_during_the_guards_window_is_refused() {
    let h = harness();
    h.mock_claude_config();
    let home = h.home.clone();
    // The profile check runs between the identity read and the commit; a
    // `/login` lands in it.
    h.on_profile(move |_| {
        std::fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount": {"emailAddress": "else@example.com", "accountUuid": "x"}}"#,
        )
        .unwrap();
        None
    });
    assert!(h.sw.add_account(None, false, None).is_err());
    assert!(h.seq()["accounts"].as_object().unwrap().is_empty());
}

// add_account_from_token

#[test]
fn token_add_stores_a_setup_token_account() {
    let h = harness();
    h.sw.add_account_from_token("sk-ant-oat01-abc", Some("me@example.com"), None, false)
        .unwrap();
    let rec = h.record("1");
    assert_eq!(rec["email"], "me@example.com");
    assert_eq!(rec["organizationUuid"], "");
    assert!(rec.get("kind").is_none());
    let creds: Value =
        serde_json::from_str(&h.sw.read_account_credentials("1", "me@example.com")).unwrap();
    assert_eq!(creds["claudeAiOauth"]["accessToken"], "sk-ant-oat01-abc");
    assert_eq!(creds["claudeAiOauth"]["scopes"], json!(["user:inference"]));
    let config: Value =
        serde_json::from_str(&h.sw.read_account_config("1", "me@example.com").unwrap()).unwrap();
    assert_eq!(config["oauthAccount"]["emailAddress"], "me@example.com");
    assert!(config["oauthAccount"]["organizationUuid"].is_null());
    // A token add does not activate the account.
    assert!(h.seq()["activeAccountNumber"].is_null());
    let out = h.stdout();
    assert!(out.contains("Added") && out.contains("(from token)"));
}

#[test]
fn token_add_detects_an_api_key() {
    let h = harness();
    h.sw.add_account_from_token("sk-ant-api03-xyz", None, None, false)
        .unwrap();
    let rec = h.record("1");
    assert_eq!(rec["email"], "api-key-1@token.local");
    assert_eq!(rec["kind"], "api_key");
    assert_eq!(
        h.sw.read_account_credentials("1", "api-key-1@token.local"),
        "sk-ant-api03-xyz"
    );
    assert!(h.stdout().contains("(from API key)"));
}

#[test]
fn token_default_emails_are_unique_per_slot() {
    let h = harness();
    h.sw.add_account_from_token("tok-a", None, None, false)
        .unwrap();
    h.sw.add_account_from_token("tok-b", None, None, false)
        .unwrap();
    h.sw.add_account_from_token("tok-c", None, Some(7), false)
        .unwrap();
    assert_eq!(h.record("1")["email"], "setup-token-1@token.local");
    assert_eq!(h.record("2")["email"], "setup-token-2@token.local");
    assert_eq!(h.record("7")["email"], "setup-token-7@token.local");
    assert_eq!(h.seq()["sequence"], json!([1, 2, 7]));
}

#[test]
fn token_update_in_place_same_email_clears_quarantine() {
    let h = harness();
    h.sw.add_account_from_token("tok-a", Some("me@example.com"), None, false)
        .unwrap();
    let stored = h.sw.read_account_credentials("1", "me@example.com");
    strike(&h, "1", "me@example.com", "", &stored);
    h.stdout();
    h.sw.add_account_from_token("tok-b", Some("me@example.com"), None, false)
        .unwrap();
    assert_eq!(h.seq()["accounts"].as_object().unwrap().len(), 1);
    assert!(
        h.sw.read_account_credentials("1", "me@example.com")
            .contains("tok-b")
    );
    assert!(!h.sw.slot_token_dead("1", "me@example.com").unwrap());
    assert!(h.stdout().contains("Updated token"));
}

#[test]
fn token_slot_refresh_and_migration_keep_settings() {
    let h = harness();
    h.sw.add_account_from_token("tok-a", Some("me@example.com"), Some(2), false)
        .unwrap();
    h.sw.set_alias("2", "box").unwrap();
    h.sw.set_account_disabled("2", true).unwrap();
    h.sw.add_account_from_token("tok-b", Some("me@example.com"), Some(2), false)
        .unwrap();
    assert_eq!(h.record("2")["alias"], "box");
    assert_eq!(h.record("2")["disabled"], true);
    h.sw.add_account_from_token("tok-c", Some("me@example.com"), Some(5), false)
        .unwrap();
    assert!(h.seq()["accounts"].get("2").is_none());
    assert_eq!(h.record("5")["alias"], "box");
    assert_eq!(h.record("5")["disabled"], true);
}

#[test]
fn token_input_validation() {
    let h = harness();
    assert!(matches!(
        h.sw.add_account_from_token("   ", None, None, false),
        Err(Error::Validation(m)) if m.contains("empty")
    ));
    assert!(matches!(
        h.sw.add_account_from_token("tok", Some("not-an-email"), None, false),
        Err(Error::Validation(m)) if m.contains("Invalid email")
    ));
    assert!(matches!(
        h.sw.add_account_from_token("tok", Some("a@b.com"), Some(0), false),
        Err(Error::Config(_))
    ));
}

#[test]
fn token_read_from_input_with_dash() {
    let h = harness();
    h.input().push("  tok-from-stdin  ");
    h.sw.add_account_from_token("-", Some("me@example.com"), None, false)
        .unwrap();
    assert!(
        h.sw.read_account_credentials("1", "me@example.com")
            .contains("tok-from-stdin")
    );
}

#[test]
fn token_cross_kind_collision_is_refused() {
    let h = harness();
    h.sw.add_account_from_token("tok", Some("me@example.com"), None, false)
        .unwrap();
    let err =
        h.sw.add_account_from_token("sk-ant-api03-k", Some("me@example.com"), None, false)
            .unwrap_err();
    assert!(matches!(err, Error::Validation(m) if m.contains("OAuth")));
}

// remove_account

#[test]
fn remove_account_deletes_files_record_and_mappings() {
    let h = harness();
    h.fleet(2);
    let store = MappingStore::new(h.env.clone(), &h.sw.backup_dir);
    store
        .set(&h.home.join("proj"), "account-2@example.test", "")
        .unwrap();
    h.input().push("y");
    h.sw.remove_account("2", false).unwrap();
    let seq = h.seq();
    assert!(seq["accounts"].get("2").is_none());
    assert_eq!(seq["sequence"], json!([1]));
    assert_eq!(
        h.sw.read_account_credentials("2", "account-2@example.test"),
        ""
    );
    assert!(store.load().is_empty());
    assert!(h.stdout().contains("Removed"));
}

#[test]
fn remove_account_declined_changes_nothing() {
    let h = harness();
    h.fleet(2);
    h.input().push("n");
    h.sw.remove_account("account-2@example.test", false)
        .unwrap();
    assert!(h.seq()["accounts"].get("2").is_some());
    assert!(h.stdout().contains("Cancelled"));
}

#[test]
fn remove_account_warns_about_the_active_one_and_accepts_an_alias() {
    let h = harness();
    h.fleet(2);
    h.sw.set_alias("1", "main").unwrap();
    h.sw.remove_account("main", true).unwrap();
    assert!(h.seq()["accounts"].get("1").is_none());
    assert!(h.stdout().contains("is currently active"));
}

#[test]
fn remove_account_asks_which_of_several_slots_an_email_names() {
    let h = harness();
    h.write_sequence(&sample_sequence_data_with_org());
    h.input().push("2");
    h.sw.remove_account("user@example.com", true).unwrap();
    assert!(h.seq()["accounts"].get("2").is_none());
    assert!(h.seq()["accounts"].get("1").is_some());
    let out = h.stdout();
    assert!(out.contains("Multiple accounts found") && out.contains("[Acme Corp]"));

    h.write_sequence(&sample_sequence_data_with_org());
    h.input().push("9");
    h.sw.remove_account("user@example.com", true).unwrap();
    assert_eq!(h.seq()["accounts"].as_object().unwrap().len(), 2);
}

#[test]
fn remove_account_refusals() {
    let h = harness();
    assert!(matches!(
        h.sw.remove_account("1", true),
        Err(Error::Config(_))
    ));
    h.fleet(1);
    assert!(matches!(
        h.sw.remove_account("bogus!", true),
        Err(Error::Validation(_))
    ));
    assert!(matches!(
        h.sw.remove_account("9", true),
        Err(Error::AccountNotFound(_))
    ));
}
