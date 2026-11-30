//! The fallback-account flag: stored and read like `disabled`
//! (`tests/test_account_policy_store.py` and `TestDisableEnableAccount`
//! style).

use serde_json::{Value, json};

use crate::Error;
use crate::switcher::Switcher;
use crate::switcher::testkit::*;

fn abc() -> Harness {
    let h = Harness::new();
    h.init();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.seed(3, "c@example.com");
    h
}

#[test]
fn marking_sets_the_flag_and_leaves_rotation_alone() {
    let h = abc();
    let before = h.seq()["lastUpdated"].clone();
    h.sw.set_account_fallback("2", true).unwrap();
    assert_eq!(h.record("2")["fallback"], json!(true));
    assert_ne!(h.seq()["lastUpdated"], before);
    assert!(h.sw.is_account_fallback("2").unwrap());
    assert_eq!(h.sw.fallback_account_numbers().unwrap(), vec!["2"]);
    // Still switchable (an explicit or last-resort target) ...
    assert_eq!(
        h.sw.switchable_account_numbers().unwrap(),
        vec!["1", "2", "3"]
    );
    // ... but out of the primary rotation.
    assert_eq!(
        h.sw.primary_switchable_account_numbers().unwrap(),
        vec!["1", "3"]
    );
    assert!(
        h.stdout()
            .contains("Marked Account-2 (b@example.com) as a fallback account.")
    );
}

#[test]
fn unmarking_pops_the_key() {
    let h = abc();
    let pristine = h.record("2");
    h.sw.set_account_fallback("2", true).unwrap();
    h.stdout();
    h.sw.set_account_fallback("2", false).unwrap();
    assert!(!h.record("2").contains_key("fallback"));
    assert_eq!(h.record("2"), pristine, "round-tripping leaves no residue");
    assert!(!h.sw.is_account_fallback("2").unwrap());
    assert_eq!(
        h.sw.primary_switchable_account_numbers().unwrap(),
        vec!["1", "2", "3"]
    );
    let out = h.stdout();
    assert!(out.contains("Unmarked Account-2"));
    assert!(out.contains("back in the primary rotation"));
}

#[test]
fn an_untouched_store_never_mentions_fallback() {
    let h = abc();
    h.sw.set_account_disabled("1", true).unwrap();
    h.sw.set_account_threshold("2", Some(&json!(85.0))).unwrap();
    assert!(
        !String::from_utf8(h.sequence_bytes())
            .unwrap()
            .contains("fallback")
    );
    assert!(h.sw.fallback_account_numbers().unwrap().is_empty());
}

#[test]
fn repeated_marks_are_no_ops_that_write_nothing() {
    let h = abc();
    h.sw.set_account_fallback("2", true).unwrap();
    h.stdout();
    let before = h.sequence_bytes();
    h.sw.set_account_fallback("2", true).unwrap();
    assert!(h.stdout().contains("is already a fallback account"));
    assert_eq!(h.sequence_bytes(), before);
    h.sw.set_account_fallback("1", false).unwrap();
    assert!(h.stdout().contains("is already not a fallback account"));
    assert_eq!(h.sequence_bytes(), before);
}

#[test]
fn resolves_email_and_alias_and_refuses_unknowns() {
    let h = abc();
    h.sw.set_account_fallback("c@example.com", true).unwrap();
    assert!(h.sw.is_account_fallback("3").unwrap());
    h.sw.set_alias("1", "spare").unwrap();
    h.sw.set_account_fallback("spare", true).unwrap();
    assert_eq!(h.sw.fallback_account_numbers().unwrap(), vec!["1", "3"]);
    let before = h.sequence_bytes();
    assert!(matches!(
        h.sw.set_account_fallback("99", true),
        Err(Error::AccountNotFound(_))
    ));
    assert_eq!(h.sequence_bytes(), before);
}

#[test]
fn no_managed_accounts_is_a_config_error() {
    let h = Harness::new();
    assert!(matches!(
        h.sw.set_account_fallback("1", true),
        Err(Error::Config(_))
    ));
}

#[test]
fn marking_the_active_account_says_it_stays_live() {
    let h = abc();
    h.sw.set_account_fallback("1", true).unwrap();
    assert!(h.stdout().contains("It is the active account"));
}

#[test]
fn leaving_no_primary_account_warns() {
    let h = Harness::new();
    h.init();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.sw.set_account_fallback("1", true).unwrap();
    assert!(!h.stdout().contains("No primary accounts remain"));
    h.sw.set_account_fallback("2", true).unwrap();
    assert!(
        h.stdout()
            .contains("No primary accounts remain in rotation")
    );
    assert!(
        h.sw.primary_switchable_account_numbers()
            .unwrap()
            .is_empty()
    );
    assert_eq!(h.sw.switchable_account_numbers().unwrap(), vec!["1", "2"]);
}

#[test]
fn a_disabled_primary_also_counts_toward_the_warning() {
    let h = Harness::new();
    h.init();
    h.seed(1, "a@example.com");
    h.seed(2, "b@example.com");
    h.sw.set_account_disabled("1", true).unwrap();
    h.stdout();
    h.sw.set_account_fallback("2", true).unwrap();
    assert!(
        h.stdout()
            .contains("No primary accounts remain in rotation")
    );
}

#[test]
fn disabled_and_fallback_is_just_disabled() {
    let h = abc();
    h.sw.set_account_fallback("2", true).unwrap();
    h.sw.set_account_disabled("2", true).unwrap();
    assert!(h.sw.is_account_fallback("2").unwrap());
    assert_eq!(h.sw.switchable_account_numbers().unwrap(), vec!["1", "3"]);
    assert_eq!(
        h.sw.primary_switchable_account_numbers().unwrap(),
        vec!["1", "3"]
    );
    assert_eq!(h.sw.disabled_account_numbers().unwrap(), vec!["2"]);
    // Re-enabling returns it to rotation still as a fallback.
    h.sw.set_account_disabled("2", false).unwrap();
    assert_eq!(
        h.sw.switchable_account_numbers().unwrap(),
        vec!["1", "2", "3"]
    );
    assert_eq!(
        h.sw.primary_switchable_account_numbers().unwrap(),
        vec!["1", "3"]
    );
}

#[test]
fn fallback_from_data_reads_already_loaded_data_and_degrades() {
    let h = abc();
    let mut data = h.seq();
    assert!(!Switcher::fallback_from_data(&data, "2"));
    assert!(!Switcher::fallback_from_data(&data, "99"));
    data["accounts"]["2"]["fallback"] = json!(true);
    assert!(Switcher::fallback_from_data(&data, "2"));
    // Hand edits read by Python truthiness, like `disabled`.
    for (v, expect) in [
        (json!(false), false),
        (json!(0), false),
        (json!(""), false),
        (Value::Null, false),
        (json!(1), true),
        (json!("yes"), true),
    ] {
        data["accounts"]["2"]["fallback"] = v.clone();
        assert_eq!(Switcher::fallback_from_data(&data, "2"), expect, "{v}");
    }
}

#[test]
fn fallback_survives_the_carried_settings_path() {
    // A `--slot` rebuild keeps exactly USER_ACCOUNT_SETTINGS: build a new
    // record from identity fields, reattach the carried settings, and the
    // account is still a fallback.
    let h = abc();
    h.sw.set_account_fallback("2", true).unwrap();
    assert!(Switcher::USER_ACCOUNT_SETTINGS.contains(&"fallback"));
    let old = h.record("2");
    let mut rebuilt = json!({
        "email": "b@example.com", "uuid": "uuid-2-new",
        "organizationUuid": "", "organizationName": "", "added": "2026-01-01T00:00:00Z",
    })
    .as_object()
    .unwrap()
    .clone();
    rebuilt.extend(Switcher::carried_settings(Some(&old)));
    let mut data = h.seq();
    data["accounts"]["2"] = Value::Object(rebuilt);
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    assert!(h.sw.is_account_fallback("2").unwrap());
    assert_eq!(
        h.sw.primary_switchable_account_numbers().unwrap(),
        vec!["1", "3"]
    );
}

#[test]
fn swap_and_move_carry_the_flag_with_the_account() {
    let h = abc();
    h.sw.set_account_fallback("1", true).unwrap();
    h.sw.swap_accounts("1", "3").unwrap();
    assert!(h.sw.is_account_fallback("3").unwrap());
    assert!(!h.sw.is_account_fallback("1").unwrap());
    h.sw.move_account("3", "7").unwrap();
    assert!(h.sw.is_account_fallback("7").unwrap());
    assert_eq!(h.sw.fallback_account_numbers().unwrap(), vec!["7"]);
}
