//! Ports `tests/test_account_policy_store.py`,
//! `tests/test_account_policy_stray_standby_key.py` (the store-level parts),
//! and `test_switcher.py`'s `TestDisableEnableAccount` (the parts in this
//! slice's range). Tests that drive later-range methods (`add_account`,
//! `add_account_from_token`, `switch`, `list_accounts`, `accounts_snapshot`,
//! transfer, the autoswitch engine, the CLI) stay with those slices.

use serde_json::{Value, json};

use crate::Error;
use crate::models::AccountPolicy;
use crate::switcher::Switcher;
use crate::switcher::testkit::*;

fn policy(threshold: Option<f64>, priority: i64) -> AccountPolicy {
    AccountPolicy {
        threshold,
        priority,
    }
}

// -- TestPolicyFromData ----------------------------------------------------

#[test]
fn missing_record_and_bare_record_yield_the_default() {
    let h = Harness::new();
    h.fleet(3);
    let data = h.seq();
    assert_eq!(
        Switcher::policy_from_data(&data, "99"),
        AccountPolicy::default()
    );
    assert_eq!(
        Switcher::policy_from_data(&data, "1"),
        AccountPolicy::default()
    );
}

#[test]
fn reads_a_written_threshold() {
    let h = Harness::new();
    h.fleet(3);
    h.sw.set_account_threshold("1", Some(&json!(85.0))).unwrap();
    assert_eq!(
        Switcher::policy_from_data(&h.seq(), "1"),
        policy(Some(85.0), 0)
    );
}

#[test]
fn unreadable_threshold_degrades_to_none() {
    // A hand edit can carry anything, NaN and Infinity included (Python's
    // json.dumps writes them; serde_json reads them as not-JSON, so those two
    // arms check the whole file degrading instead).
    let garbage = [
        json!("garbage"),
        json!(""),
        Value::Null,
        json!([]),
        json!({}),
        json!(true),
        json!(20),
        json!(100),
    ];
    for g in garbage {
        let h = Harness::new();
        h.fleet(3);
        let mut data = h.seq();
        data["accounts"]["1"]["threshold"] = g.clone();
        h.hand_edit(&crate::pyjson::dumps_indent2(&Value::Object(data)));
        assert_eq!(
            Switcher::policy_from_data(&h.seq(), "1"),
            policy(None, 0),
            "{g}"
        );
    }
}

#[test]
fn numeric_string_threshold_is_read() {
    let h = Harness::new();
    h.fleet(3);
    let mut data = h.seq();
    data["accounts"]["1"]["threshold"] = json!("85");
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    assert_eq!(
        Switcher::policy_from_data(&h.seq(), "1").threshold,
        Some(85.0)
    );
}

#[test]
fn unreadable_priority_degrades_to_zero() {
    let h = Harness::new();
    h.fleet(1);
    let mut data = h.seq();
    data["accounts"]["1"]["priority"] = json!("high");
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    assert_eq!(Switcher::policy_from_data(&h.seq(), "1").priority, 0);
}

// -- TestSetAccountThreshold -----------------------------------------------

#[test]
fn threshold_write_stamps_last_updated() {
    let h = Harness::new();
    h.fleet(3);
    let before = h.seq()["lastUpdated"].clone();
    h.sw.set_account_threshold("2", Some(&json!(85.0))).unwrap();
    let data = h.seq();
    assert_eq!(data["accounts"]["2"]["threshold"].as_f64(), Some(85.0));
    assert_ne!(data["lastUpdated"], before);
    assert!(
        h.stdout()
            .contains("Set Account-2 (account-2@example.test) threshold to 85%.")
    );
}

#[test]
fn threshold_resolves_an_email() {
    let h = Harness::new();
    h.fleet(3);
    h.sw.set_account_threshold("account-3@example.test", Some(&json!(90.0)))
        .unwrap();
    assert_eq!(h.record("3")["threshold"].as_f64(), Some(90.0));
}

#[test]
fn threshold_unknown_identifier_writes_nothing() {
    let h = Harness::new();
    h.fleet(3);
    let before = h.sequence_bytes();
    assert!(matches!(
        h.sw.set_account_threshold("nope@example.test", Some(&json!(85.0))),
        Err(Error::AccountNotFound(_))
    ));
    assert_eq!(h.sequence_bytes(), before);
}

#[test]
fn threshold_without_managed_accounts_is_a_config_error() {
    let h = Harness::new();
    h.init();
    std::fs::remove_file(&h.sw.sequence_file).unwrap();
    assert!(matches!(
        h.sw.set_account_threshold("1", Some(&json!(85.0))),
        Err(Error::Config(_))
    ));
}

#[test]
fn invalid_threshold_writes_nothing() {
    for bad in [
        json!(20),
        json!(100),
        json!("abc"),
        json!("nan"),
        json!("inf"),
    ] {
        let h = Harness::new();
        h.fleet(3);
        let before = h.sequence_bytes();
        assert!(
            matches!(
                h.sw.set_account_threshold("1", Some(&bad)),
                Err(Error::InvalidValue(_))
            ),
            "{bad}"
        );
        assert_eq!(h.sequence_bytes(), before);
    }
}

#[test]
fn threshold_is_normalized_to_a_float() {
    let h = Harness::new();
    h.fleet(3);
    h.sw.set_account_threshold("1", Some(&json!("85"))).unwrap();
    let stored = h.record("1")["threshold"].clone();
    assert!(stored.is_f64());
    assert_eq!(stored.as_f64(), Some(85.0));
    assert!(
        String::from_utf8(h.sequence_bytes())
            .unwrap()
            .contains("\"threshold\": 85.0")
    );
}

#[test]
fn clearing_pops_the_key_and_an_absent_key_is_a_no_op() {
    let h = Harness::new();
    h.fleet(3);
    h.sw.set_account_threshold("1", None).unwrap();
    assert!(h.stdout().contains("has no threshold override"));
    assert!(!h.record("1").contains_key("threshold"));
    h.sw.set_account_threshold("1", Some(&json!(85.0))).unwrap();
    assert!(h.record("1").contains_key("threshold"));
    h.sw.set_account_threshold("1", None).unwrap();
    assert!(!h.record("1").contains_key("threshold"));
}

#[test]
fn threshold_overwrite_replaces_and_a_repeat_writes_nothing() {
    let h = Harness::new();
    h.fleet(3);
    h.sw.set_account_threshold("1", Some(&json!(85.0))).unwrap();
    h.sw.set_account_threshold("1", Some(&json!(90.0))).unwrap();
    assert_eq!(h.record("1")["threshold"].as_f64(), Some(90.0));
    h.stdout();
    let before = h.sequence_bytes();
    h.sw.set_account_threshold("1", Some(&json!(90))).unwrap();
    assert!(h.stdout().contains("is already at 90%."));
    assert_eq!(h.sequence_bytes(), before);
}

// -- TestOmitWhenDefault ---------------------------------------------------

#[test]
fn untouched_records_stay_identical() {
    let h = Harness::new();
    h.fleet(3);
    assert!(
        !String::from_utf8(h.sequence_bytes())
            .unwrap()
            .contains("threshold")
    );
    let before_2 = h.record("2");
    let before_1 = h.record("1");
    h.sw.set_account_threshold("1", Some(&json!(85.0))).unwrap();
    assert_eq!(h.record("2"), before_2);
    h.sw.set_account_threshold("1", None).unwrap();
    assert_eq!(h.record("1"), before_1, "round-tripping leaves no residue");
}

// -- TestAccountPolicies ---------------------------------------------------

#[test]
fn account_policies_cover_every_slot_in_sequence_order() {
    let h = Harness::new();
    h.fleet(3);
    h.sw.set_account_threshold("2", Some(&json!(85.0))).unwrap();
    let policies = h.sw.account_policies().unwrap();
    assert_eq!(
        policies,
        vec![
            ("1".into(), AccountPolicy::default()),
            ("2".into(), policy(Some(85.0), 0)),
            ("3".into(), AccountPolicy::default()),
        ]
    );
}

#[test]
fn empty_store_yields_no_policies() {
    let h = Harness::new();
    h.init();
    assert!(h.sw.account_policies().unwrap().is_empty());
}

// -- set_account_priority --------------------------------------------------

#[test]
fn priority_set_and_clear() {
    let h = Harness::new();
    h.fleet(2);
    h.sw.set_account_priority("1", Some(&json!(2))).unwrap();
    assert_eq!(h.record("1")["priority"], json!(2));
    assert!(
        h.stdout()
            .contains("Account-1 (account-1@example.test) priority: 2")
    );
    h.sw.set_account_priority("1", Some(&json!(0))).unwrap();
    assert!(!h.record("1").contains_key("priority"));
    h.sw.set_account_priority("1", None).unwrap();
    assert!(!h.record("1").contains_key("priority"));
    let before = h.sequence_bytes();
    assert!(matches!(
        h.sw.set_account_priority("1", Some(&json!(-1))),
        Err(Error::InvalidValue(_))
    ));
    assert_eq!(h.sequence_bytes(), before);
}

// -- TestPolicySurvivesRenumber --------------------------------------------

#[test]
fn swap_carries_threshold_and_invents_nothing() {
    let h = Harness::new();
    h.fleet(3);
    h.sw.set_account_threshold("1", Some(&json!(85.0))).unwrap();
    h.sw.swap_accounts("1", "3").unwrap();
    assert_eq!(h.record("3")["threshold"].as_f64(), Some(85.0));
    assert!(!h.record("1").contains_key("threshold"));
    let policies = h.sw.account_policies().unwrap();
    assert_eq!(policies[0], ("1".into(), AccountPolicy::default()));
    assert_eq!(policies[2], ("3".into(), policy(Some(85.0), 0)));
}

#[test]
fn move_carries_policy() {
    let h = Harness::new();
    h.fleet(3);
    h.sw.set_account_threshold("2", Some(&json!(90.0))).unwrap();
    h.sw.move_account("2", "5").unwrap();
    assert_eq!(h.record("5")["threshold"].as_f64(), Some(90.0));
    assert!(!h.seq()["accounts"].as_object().unwrap().contains_key("2"));
}

// -- TestCarriedSettings ---------------------------------------------------

#[test]
fn carried_settings_copy_only_the_user_set_fields() {
    let record = json!({
        "email": "a@example.test", "uuid": "u", "organizationUuid": "",
        "organizationName": "", "added": "2024-01-01T00:00:00Z", "kind": "api_key",
        "alias": "work", "disabled": true, "fallback": true, "threshold": 85.0, "priority": 2,
    });
    assert_eq!(
        Value::Object(Switcher::carried_settings(record.as_object())),
        json!({"alias": "work", "disabled": true, "fallback": true, "threshold": 85.0, "priority": 2})
    );
}

#[test]
fn carried_settings_keep_absent_keys_absent() {
    assert!(Switcher::carried_settings(json!({"email": "a@example.test"}).as_object()).is_empty());
    assert!(Switcher::carried_settings(json!({"threshold": null}).as_object()).is_empty());
    assert!(Switcher::carried_settings(None).is_empty());
}

#[test]
fn every_setter_written_key_is_carried() {
    // Whatever the setters put on a record is exactly what a rebuild keeps,
    // so a new per-account setting cannot be added to one side only.
    let h = Harness::new();
    h.fleet(1);
    let before = h.record("1");
    h.sw.set_alias("1", "work").unwrap();
    h.sw.set_account_disabled("1", true).unwrap();
    h.sw.set_account_fallback("1", true).unwrap();
    h.sw.set_account_threshold("1", Some(&json!(85.0))).unwrap();
    h.sw.set_account_priority("1", Some(&json!(2))).unwrap();
    let record = h.record("1");
    let written: serde_json::Map<String, Value> = record
        .iter()
        .filter(|(k, _)| !before.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(written.len(), Switcher::USER_ACCOUNT_SETTINGS.len());
    let mut carried = Switcher::carried_settings(Some(&record));
    carried.sort_keys();
    let mut written = written;
    written.sort_keys();
    assert_eq!(carried, written);
}

// -- test_account_policy_stray_standby_key.py ------------------------------

fn write_stray_standby(h: &Harness, num: &str) {
    let mut data = h.seq();
    data["accounts"][num]["standby"] = json!(true);
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
}

#[test]
fn stray_standby_key_reads_as_the_default_policy() {
    let h = Harness::new();
    h.fleet(3);
    write_stray_standby(&h, "1");
    assert_eq!(Switcher::policy_from_data(&h.seq(), "1"), policy(None, 0));
}

#[test]
fn an_unrelated_write_keeps_the_stray_key() {
    let h = Harness::new();
    h.fleet(3);
    write_stray_standby(&h, "1");
    h.sw.set_account_threshold("1", Some(&json!(70.0))).unwrap();
    let record = h.switcher().get_sequence_data().unwrap().unwrap()["accounts"]["1"].clone();
    assert_eq!(record["standby"], json!(true));
    assert_eq!(record["threshold"].as_f64(), Some(70.0));
}

// -- TestDisableEnableAccount ----------------------------------------------

fn abc() -> Harness {
    let h = Harness::new();
    h.init();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.seed(3, "c@example.com");
    h
}

#[test]
fn disable_sets_flag_and_excludes_from_rotation() {
    let h = abc();
    h.sw.set_account_disabled("2", true).unwrap();
    assert!(h.sw.is_account_disabled("2").unwrap());
    assert_eq!(h.sw.disabled_account_numbers().unwrap(), vec!["2"]);
    assert_eq!(h.sw.switchable_account_numbers().unwrap(), vec!["1", "3"]);
    assert_eq!(h.record("2")["disabled"], json!(true));
    assert!(h.stdout().contains("Disabled Account-2"));
}

#[test]
fn enable_clears_flag_and_restores_position() {
    let h = abc();
    h.sw.set_account_disabled("2", true).unwrap();
    h.stdout();
    h.sw.set_account_disabled("2", false).unwrap();
    assert!(!h.sw.is_account_disabled("2").unwrap());
    assert!(h.sw.disabled_account_numbers().unwrap().is_empty());
    assert_eq!(
        h.sw.switchable_account_numbers().unwrap(),
        vec!["1", "2", "3"]
    );
    assert!(!h.record("2").contains_key("disabled"));
    let out = h.stdout();
    assert!(out.contains("Enabled Account-2"));
    assert!(out.contains("It is back in the rotation."));
}

#[test]
fn disable_by_email_and_alias() {
    let h = abc();
    h.sw.set_account_disabled("b@example.com", true).unwrap();
    assert!(h.sw.is_account_disabled("2").unwrap());
    h.sw.set_account_disabled("2", false).unwrap();
    h.sw.set_alias("2", "dev").unwrap();
    h.sw.set_account_disabled("dev", true).unwrap();
    assert_eq!(h.sw.switchable_account_numbers().unwrap(), vec!["1", "3"]);
    h.sw.set_account_disabled("dev", false).unwrap();
    assert!(!h.sw.is_account_disabled("2").unwrap());
}

#[test]
fn repeated_disable_and_enable_are_no_ops() {
    let h = abc();
    h.sw.set_account_disabled("2", true).unwrap();
    h.stdout();
    let before = h.sequence_bytes();
    h.sw.set_account_disabled("2", true).unwrap();
    assert!(h.stdout().contains("already disabled"));
    assert_eq!(h.sequence_bytes(), before);
    h.sw.set_account_disabled("1", false).unwrap();
    assert!(h.stdout().contains("already enabled"));
}

#[test]
fn disable_unknown_account_raises() {
    let h = abc();
    assert!(matches!(
        h.sw.set_account_disabled("99", true),
        Err(Error::AccountNotFound(_))
    ));
}

#[test]
fn readd_after_remove_does_not_inherit_disabled() {
    let h = abc();
    h.sw.set_account_disabled("2", true).unwrap();
    let mut data = h.seq();
    data["accounts"].as_object_mut().unwrap().shift_remove("2");
    let seq: Vec<Value> = data["sequence"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v.as_i64() != Some(2))
        .cloned()
        .collect();
    data.insert("sequence".into(), Value::Array(seq));
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    h.seed(2, "b@example.com");
    assert!(!h.sw.is_account_disabled("2").unwrap());
}

#[test]
fn disable_active_account_warns_but_sets_flag() {
    let h = abc();
    h.sw.set_account_disabled("1", true).unwrap();
    assert!(h.stdout().contains("active account"));
    assert!(h.sw.is_account_disabled("1").unwrap());
}

#[test]
fn disabling_the_last_rotation_account_warns() {
    let h = Harness::new();
    h.init();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.sw.set_account_disabled("1", true).unwrap();
    h.stdout();
    h.sw.set_account_disabled("2", true).unwrap();
    assert!(h.stdout().contains("No accounts remain in rotation"));
}

#[test]
fn switchable_needs_both_backups() {
    let h = abc();
    // Slot 3 loses its config backup: no longer switchable.
    h.sw.delete_config_backup("3", "c@example.com").unwrap();
    assert!(!h.sw.account_is_switchable("3").unwrap());
    assert!(!h.sw.account_is_switchable("9").unwrap());
    assert_eq!(h.sw.switchable_account_numbers().unwrap(), vec!["1", "2"]);
}
