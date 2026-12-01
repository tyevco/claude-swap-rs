//! `switch` and `switch_to`: the rotation, the usage-aware strategies, the
//! fresh-machine path, fallback accounts and the self-switch no-op. Ports
//! `test_switcher.py`'s `TestSwitchSkipsBrokenSlots`, `TestUsageAwareSwitch`
//! (the cases that run `switch`), `TestSwitchToSelfSlotAndForce`,
//! `TestSwitchRemoveGatesAcceptAlias` (the switch half),
//! `TestResolveIdentifierAmbiguity` (the switch half) and the `switch` /
//! `switch_to` cases of `test_json_output.py`. The fallback cases are new.
//!
//! Python replaces `_usage_by_account` and `list_accounts` with mocks; here
//! the usage request answers per account ([`answer_usage`]) and the
//! post-switch list really runs. Every harness answers the profile lookup
//! with "unresolved", so nothing reaches the network.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::Error;
use crate::oauth::UsageOutcome;
use crate::pyjson;
use crate::switcher::testkit::*;

fn pct(p: f64) -> Option<Value> {
    Some(json!({"five_hour": {"pct": p}, "seven_day": {"pct": 0.0}}))
}

fn model_usage(five_h: f64, fable: f64) -> Option<Value> {
    Some(
        json!({"five_hour": {"pct": five_h}, "seven_day": {"pct": 0.0},
        "scoped": [{"name": "Fable", "pct": fable}]}),
    )
}

/// Answer each account's usage request: `Some` a reading, `None` a failure.
fn answer_usage(h: &Harness, table: &[(&str, Option<Value>)]) {
    let table: HashMap<String, Option<Value>> = table
        .iter()
        .map(|(n, v)| ((*n).to_owned(), v.clone()))
        .collect();
    h.on_usage(
        move |_, call| match table.get(call.account_num).cloned().flatten() {
            Some(u) => UsageOutcome {
                usage: Some(u),
                ..Default::default()
            },
            None => UsageOutcome {
                error: Some("http-500".into()),
                ..Default::default()
            },
        },
    );
}

/// `n` seeded slots (`account-<n>@example.test`), slot 1 live.
fn live_fleet(n: i64) -> Harness {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.fleet(n);
    h.make_live("account-1@example.test", 1);
    h
}

fn active(h: &Harness) -> Value {
    h.seq()["activeAccountNumber"].clone()
}

/// `_seed(..., creds=False)` / `config=False`: a slot missing a backup.
fn break_slot(h: &Harness, num: &str, email: &str, creds: bool, config: bool) {
    if !creds {
        h.sw.delete_account_credentials_strict(num, email).unwrap();
    }
    if !config {
        std::fs::remove_file(h.sw.config_backup_path(num, email)).unwrap();
    }
}

fn email(n: i64) -> String {
    format!("account-{n}@example.test")
}

fn live_config(h: &Harness) -> Value {
    serde_json::from_str(&std::fs::read_to_string(h.home.join(".claude.json")).unwrap()).unwrap()
}

fn live_creds(h: &Harness) -> String {
    h.sw.read_credentials().unwrap()
}

const NO_MODELS: &[&str] = &[];

// -- plain rotation ----------------------------------------------------------

#[test]
fn rotation_moves_to_the_next_slot_and_backs_up_the_outgoing_one() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert_eq!(active(&h), json!(2));
    assert_eq!(
        live_config(&h)["oauthAccount"]["emailAddress"],
        "account-2@example.test"
    );
    // The live login went into slot 1's backup (ownership unresolved: the
    // plain backup), and slot 2's login is live.
    assert!(
        h.sw.read_account_credentials("1", &email(1))
            .contains("sk-live-1")
    );
    assert!(live_creds(&h).contains("sk-2"));
    let out = h.stdout();
    assert!(out.contains("Switched to Account-2 (account-2@example.test)"));
    assert!(out.contains("Accounts:"), "the post-switch list ran: {out}");
    assert!(out.contains("New account is active on your next message"));
}

#[test]
fn rotation_wraps_around_the_sequence() {
    let h = live_fleet(2);
    answer_usage(&h, &[]);
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert_eq!(active(&h), json!(1));
    assert!(live_creds(&h).contains("sk-live-1"));
}

#[test]
fn rotation_keeps_the_rest_of_the_live_config() {
    let h = live_fleet(2);
    answer_usage(&h, &[]);
    let mut cfg = live_config(&h);
    cfg["numStartups"] = json!(9);
    cfg["projects"] = json!({"/x": {}});
    std::fs::write(h.home.join(".claude.json"), pyjson::dumps(&cfg)).unwrap();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    let cfg = live_config(&h);
    assert_eq!(cfg["numStartups"], 9);
    assert_eq!(cfg["projects"], json!({"/x": {}}));
    assert_eq!(cfg["oauthAccount"]["accountUuid"], "uuid-2");
}

#[test]
fn rotation_skips_broken_next_slot() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    break_slot(&h, "2", &email(2), false, true);
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert!(h.stdout().contains("Skipping Account-2"));
    assert_eq!(active(&h), json!(3));
}

#[test]
fn rotation_no_valid_targets_returns_without_error() {
    let h = live_fleet(2);
    break_slot(&h, "2", &email(2), false, true);
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    let out = h.stdout();
    assert!(out.contains("Skipping Account-2"));
    assert!(out.contains("No other accounts have valid"));
    assert_eq!(active(&h), json!(1));
}

#[test]
fn rotation_skips_a_disabled_slot() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    h.sw.set_account_disabled("2", true).unwrap();
    h.stdout();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert!(h.stdout().contains("Skipping Account-2 (disabled)"));
    assert_eq!(active(&h), json!(3));
}

#[test]
fn switch_without_a_roster_is_a_config_error() {
    let h = Harness::new();
    let err = h.sw.switch(None, false, NO_MODELS, None).unwrap_err();
    assert!(matches!(err, Error::Config(m) if m == "No accounts are managed yet"));
}

#[test]
fn only_one_account_is_a_no_op() {
    let h = live_fleet(1);
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert!(h.stdout().contains("Only one account is managed"));
    let payload = h.sw.switch(None, true, NO_MODELS, None).unwrap().unwrap();
    assert_eq!(payload["switched"], false);
    assert_eq!(payload["reason"], "only-one-account");
    assert_eq!(
        payload["to"],
        json!({"number": 1, "email": "account-1@example.test"})
    );
    assert_eq!(payload["from"], payload["to"]);
}

#[test]
fn an_unmanaged_live_account_is_added_in_text_mode_and_reported_in_json() {
    let h = live_fleet(2);
    h.make_live("stranger@example.test", 9);
    let payload = h.sw.switch(None, true, NO_MODELS, None).unwrap().unwrap();
    assert_eq!(payload["reason"], "unmanaged-account");
    assert_eq!(
        payload["from"],
        json!({"number": null, "email": "stranger@example.test"})
    );
    assert!(
        h.seq()["accounts"].get("3").is_none(),
        "JSON never auto-adds"
    );

    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    let out = h.stdout();
    assert!(out.contains("Active account 'stranger@example.test' was not managed."));
    assert!(out.contains("automatically added as Account-3"));
    assert_eq!(h.record("3")["email"], "stranger@example.test");
}

#[test]
fn json_rotation_reports_from_and_to_and_prints_nothing() {
    let h = live_fleet(2);
    answer_usage(&h, &[]);
    let payload = h.sw.switch(None, true, NO_MODELS, None).unwrap().unwrap();
    assert_eq!(payload["schemaVersion"], 1);
    assert_eq!(payload["switched"], true);
    assert_eq!(payload["strategy"], "rotation");
    assert_eq!(payload["reason"], "switched");
    assert_eq!(
        payload["from"],
        json!({"number": 1, "email": "account-1@example.test"})
    );
    assert_eq!(
        payload["to"],
        json!({"number": 2, "email": "account-2@example.test"})
    );
    assert_eq!(
        payload["message"],
        "Switched to Account-2 (account-2@example.test)"
    );
    assert_eq!(payload["warnings"], json!([]));
    assert_eq!(h.stdout(), "");
}

#[test]
fn json_skips_ride_in_warnings() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    h.sw.set_account_disabled("2", true).unwrap();
    h.stdout();
    let payload = h.sw.switch(None, true, NO_MODELS, None).unwrap().unwrap();
    assert_eq!(payload["warnings"], json!(["Skipped Account-2 (disabled)"]));
    assert_eq!(payload["to"]["number"], 3);
    assert_eq!(h.stdout(), "");
}

#[test]
fn json_no_valid_target() {
    let h = live_fleet(2);
    break_slot(&h, "2", &email(2), true, false);
    let payload = h.sw.switch(None, true, NO_MODELS, None).unwrap().unwrap();
    assert_eq!(payload["reason"], "no-valid-target");
    assert_eq!(
        payload["warnings"],
        json!(["Skipped Account-2 (no stored credentials/config)"])
    );
    assert_eq!(payload["from"], payload["to"]);
}

#[test]
fn rotation_onto_the_slot_already_live_is_a_no_op() {
    // Recorded active is 2 but the live login is slot 3: plain rotation
    // anchors on the record and lands on 3, the slot already in use.
    let h = live_fleet(3);
    let mut data = h.seq();
    data.insert("activeAccountNumber".into(), json!(2));
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    h.make_live(&email(3), 3);
    // The live bytes are slot 3's backup: provably its own.
    h.sw.write_credentials(&h.sw.read_account_credentials("3", &email(3)))
        .unwrap();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert!(
        h.stdout()
            .contains("Already on Account-3 (account-3@example.test)")
    );
    assert_eq!(active(&h), json!(2), "nothing was written");
}

// -- the fresh-machine path --------------------------------------------------

/// Slots with no live login at all (right after an import).
fn fresh_fleet(n: i64) -> Harness {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.fleet(n);
    h
}

#[test]
fn fresh_machine_activates_the_recorded_slot() {
    let h = fresh_fleet(2);
    let mut data = h.seq();
    data.insert("activeAccountNumber".into(), json!(2));
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    let payload = h.sw.switch(None, true, NO_MODELS, None).unwrap().unwrap();
    assert_eq!(payload["from"], Value::Null);
    assert_eq!(payload["to"]["number"], 2);
    assert_eq!(payload["switched"], true);
    assert!(live_creds(&h).contains("sk-2"));
    assert_eq!(live_config(&h)["oauthAccount"]["emailAddress"], email(2));
    // Nothing live to preserve: no safety copy.
    assert!(h.sw.list_unclaimed_credentials().is_empty());
}

#[test]
fn fresh_machine_prints_activated() {
    let h = fresh_fleet(2);
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    let out = h.stdout();
    assert!(out.contains("Activated Account-1 (account-1@example.test)"));
    assert_eq!(active(&h), json!(1));
}

#[test]
fn fresh_machine_skips_broken_preferred_target() {
    let h = fresh_fleet(2);
    break_slot(&h, "1", &email(1), false, true);
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert!(h.stdout().contains("Skipping Account-1"));
    assert_eq!(active(&h), json!(2));
}

#[test]
fn fresh_machine_skips_disabled_preferred_target() {
    let h = fresh_fleet(2);
    h.sw.set_account_disabled("1", true).unwrap();
    h.stdout();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert!(h.stdout().contains("Skipping Account-1 (disabled)"));
    assert_eq!(active(&h), json!(2));
}

#[test]
fn fresh_machine_all_broken_raises() {
    let h = fresh_fleet(2);
    break_slot(&h, "1", &email(1), false, true);
    break_slot(&h, "2", &email(2), true, false);
    let err = h.sw.switch(None, false, NO_MODELS, None).unwrap_err();
    assert!(matches!(err, Error::Config(m) if m.contains("No managed accounts have valid")));
}

#[test]
fn fresh_machine_all_disabled_raises() {
    let h = fresh_fleet(2);
    h.sw.set_account_disabled("1", true).unwrap();
    h.sw.set_account_disabled("2", true).unwrap();
    let err = h.sw.switch(None, false, NO_MODELS, None).unwrap_err();
    assert!(matches!(err, Error::Config(m) if m.contains("No accounts remain in rotation")));
}

// -- usage-aware strategies --------------------------------------------------

fn strategy(h: &Harness, s: &str) {
    h.sw.switch(Some(s), false, NO_MODELS, None).unwrap();
}

#[test]
fn best_switches_to_more_headroom() {
    let h = live_fleet(3);
    answer_usage(&h, &[("1", pct(50.0)), ("2", pct(90.0)), ("3", pct(20.0))]);
    strategy(&h, "best");
    assert_eq!(active(&h), json!(3));
}

#[test]
fn best_stays_when_current_is_already_best() {
    let h = live_fleet(2);
    answer_usage(&h, &[("1", pct(89.0)), ("2", pct(100.0))]);
    strategy(&h, "best");
    let out = h.stdout();
    assert!(out.contains("Already on the account with the most remaining quota"));
    assert!(!out.contains("Accounts:"), "no switch, no post-switch list");
    assert_eq!(active(&h), json!(1));
}

#[test]
fn best_all_exhausted_stays_put() {
    let h = live_fleet(3);
    answer_usage(
        &h,
        &[("1", pct(100.0)), ("2", pct(100.0)), ("3", pct(100.0))],
    );
    strategy(&h, "best");
    let out = h.stdout();
    assert!(out.contains("All accounts are at their 5h/7d limit"));
    assert!(out.contains("staying on Account-1"));
    assert_eq!(active(&h), json!(1));
}

#[test]
fn best_current_usage_unavailable_stays() {
    let h = live_fleet(2);
    answer_usage(&h, &[("1", None), ("2", pct(10.0))]);
    strategy(&h, "best");
    assert!(h.stdout().contains("Current account usage is unavailable"));
    assert_eq!(active(&h), json!(1));
}

#[test]
fn best_no_candidate_usage_stays() {
    let h = live_fleet(2);
    answer_usage(&h, &[("1", pct(50.0)), ("2", None)]);
    strategy(&h, "best");
    let out = h.stdout();
    assert!(out.contains("No other account has usage data to compare"));
    assert!(!out.contains("All accounts are at their 5h/7d limit"));
    assert_eq!(active(&h), json!(1));
}

#[test]
fn best_incomplete_comparison_stays() {
    let h = live_fleet(3);
    answer_usage(&h, &[("1", pct(50.0)), ("2", pct(90.0)), ("3", None)]);
    strategy(&h, "best");
    let out = h.stdout();
    assert!(out.contains("some usage is unavailable"));
    assert!(!out.contains("most remaining quota"));
    assert_eq!(active(&h), json!(1));
}

#[test]
fn best_current_exhausted_with_unknown_candidate_stays() {
    let h = live_fleet(3);
    answer_usage(&h, &[("1", pct(100.0)), ("2", pct(100.0)), ("3", None)]);
    strategy(&h, "best");
    let out = h.stdout();
    assert!(out.contains("some usage is unavailable"));
    assert!(!out.contains("All accounts are at their 5h/7d limit"));
    assert_eq!(active(&h), json!(1));
}

#[test]
fn best_json_no_ops_carry_their_reasons() {
    for (table, reason) in [
        (vec![("1", pct(10.0)), ("2", pct(50.0))], "already-best"),
        (
            vec![("1", pct(100.0)), ("2", pct(100.0))],
            "candidates-exhausted",
        ),
        (vec![("1", None), ("2", pct(10.0))], "usage-unavailable"),
    ] {
        let h = live_fleet(2);
        answer_usage(&h, &table);
        let payload =
            h.sw.switch(Some("best"), true, NO_MODELS, None)
                .unwrap()
                .unwrap();
        assert_eq!(payload["switched"], false);
        assert_eq!(payload["strategy"], "best");
        assert_eq!(payload["reason"], reason);
        assert_eq!(
            payload["to"],
            json!({"number": 1, "email": "account-1@example.test"})
        );
        assert_eq!(h.stdout(), "");
    }
}

#[test]
fn best_noop_json_keeps_inert_model_warning() {
    for (table, reason) in [
        (
            vec![
                ("1", model_usage(0.0, 10.0)),
                ("2", model_usage(50.0, 10.0)),
            ],
            "already-best",
        ),
        (
            vec![
                ("1", model_usage(100.0, 10.0)),
                ("2", model_usage(100.0, 10.0)),
            ],
            "candidates-exhausted",
        ),
    ] {
        let h = live_fleet(2);
        answer_usage(&h, &table);
        let payload =
            h.sw.switch(Some("best"), true, &["Fabel"], Some("cli"))
                .unwrap()
                .unwrap();
        assert_eq!(payload["reason"], reason);
        assert!(
            payload["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap().contains("Fabel")),
            "{payload}"
        );
    }
}

#[test]
fn manual_strategies_warn_on_inert_model_name() {
    let h = live_fleet(2);
    answer_usage(
        &h,
        &[("1", model_usage(0.0, 10.0)), ("2", model_usage(5.0, 10.0))],
    );
    h.sw.switch(Some("next-available"), false, &["Fabel"], Some("cli"))
        .unwrap();
    assert!(h.stdout().contains("Fabel"));
    let h = live_fleet(2);
    answer_usage(
        &h,
        &[("1", model_usage(0.0, 10.0)), ("2", model_usage(5.0, 10.0))],
    );
    h.sw.switch(Some("best"), false, &["Fable"], Some("cli"))
        .unwrap();
    assert!(!h.stdout().contains("typo"));
}

#[test]
fn best_with_models_folds_scoped_into_the_comparison() {
    let h = live_fleet(3);
    answer_usage(
        &h,
        &[
            ("1", model_usage(5.0, 90.0)),
            ("2", model_usage(5.0, 20.0)),
            ("3", model_usage(50.0, 80.0)),
        ],
    );
    h.sw.switch(Some("best"), false, &["Fable"], Some("cli"))
        .unwrap();
    assert!(
        h.stdout()
            .contains("Using configured model limits: Fable (from --model)")
    );
    assert_eq!(active(&h), json!(2));
}

#[test]
fn rotation_ignores_models() {
    let h = live_fleet(2);
    answer_usage(&h, &[]);
    h.sw.switch(None, false, &["Fable"], Some("cli")).unwrap();
    assert!(!h.stdout().contains("Using configured model limits"));
    assert_eq!(active(&h), json!(2));
}

#[test]
fn skip_exhausted_skips_limited_account() {
    let h = live_fleet(3);
    answer_usage(&h, &[("1", pct(0.0)), ("2", pct(100.0)), ("3", pct(20.0))]);
    strategy(&h, "next-available");
    assert!(h.stdout().contains("Skipping Account-2 (at 5h/7d limit)"));
    assert_eq!(active(&h), json!(3));
}

#[test]
fn next_available_with_models_skips_and_names_the_window() {
    let h = live_fleet(3);
    answer_usage(
        &h,
        &[
            ("1", model_usage(0.0, 10.0)),
            ("2", model_usage(5.0, 100.0)),
            ("3", model_usage(20.0, 20.0)),
        ],
    );
    h.sw.switch(
        Some("next-available"),
        false,
        &["Fable"],
        Some("autoswitch.model"),
    )
    .unwrap();
    let out = h.stdout();
    assert!(out.contains("Using configured model limits: Fable (from autoswitch.model)"));
    assert!(out.contains("Skipping Account-2 (at Fable limit)"));
    assert_eq!(active(&h), json!(3));
}

#[test]
fn next_available_without_models_ignores_scoped() {
    let h = live_fleet(3);
    answer_usage(
        &h,
        &[
            ("1", model_usage(0.0, 10.0)),
            ("2", model_usage(5.0, 100.0)),
            ("3", model_usage(20.0, 20.0)),
        ],
    );
    strategy(&h, "next-available");
    let out = h.stdout();
    assert!(!out.contains("Using configured model limits"));
    assert!(!out.contains("Skipping"));
    assert_eq!(active(&h), json!(2));
}

#[test]
fn skip_exhausted_all_limited_stays_put() {
    let h = live_fleet(3);
    answer_usage(&h, &[("1", pct(0.0)), ("2", pct(100.0)), ("3", pct(100.0))]);
    strategy(&h, "next-available");
    let out = h.stdout();
    assert!(out.contains("All other accounts are at their 5h/7d limit"));
    assert!(out.contains("staying on Account-1"));
    assert_eq!(active(&h), json!(1));
}

#[test]
fn skip_exhausted_json_is_candidates_exhausted() {
    let h = live_fleet(2);
    answer_usage(&h, &[("1", pct(0.0)), ("2", pct(100.0))]);
    let payload =
        h.sw.switch(Some("next-available"), true, NO_MODELS, None)
            .unwrap()
            .unwrap();
    assert_eq!(payload["reason"], "candidates-exhausted");
    assert_eq!(payload["strategy"], "next-available");
    assert_eq!(
        payload["warnings"],
        json!(["Skipped Account-2 (at 5h/7d limit)"])
    );
}

#[test]
fn skip_exhausted_unknown_usage_is_not_skipped() {
    let h = live_fleet(2);
    answer_usage(&h, &[("1", None), ("2", None)]);
    strategy(&h, "next-available");
    assert_eq!(active(&h), json!(2));
}

#[test]
fn next_available_anchors_on_live_account_under_drift() {
    let h = live_fleet(3);
    let mut data = h.seq();
    data.insert("activeAccountNumber".into(), json!(1));
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    h.make_live(&email(2), 2);
    answer_usage(&h, &[("1", pct(0.0)), ("2", pct(0.0)), ("3", pct(0.0))]);
    strategy(&h, "next-available");
    assert_eq!(active(&h), json!(3));
}

// -- fallback accounts --------------------------------------------------------

#[test]
fn rotation_passes_over_a_fallback_account() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    h.sw.set_account_fallback("2", true).unwrap();
    h.stdout();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert_eq!(active(&h), json!(3));
    assert!(!h.stdout().contains("Skipping Account-2"));
}

#[test]
fn rotation_uses_the_fallback_when_no_primary_is_left() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    h.sw.set_account_fallback("2", true).unwrap();
    h.sw.set_account_disabled("3", true).unwrap();
    h.stdout();
    let payload = h.sw.switch(None, true, NO_MODELS, None).unwrap().unwrap();
    assert_eq!(payload["to"]["number"], 2);
    assert_eq!(
        payload["warnings"],
        json!([
            "Skipped Account-3 (disabled)",
            "No primary account is available; using fallback Account-2"
        ])
    );
}

#[test]
fn rotation_from_a_fallback_returns_to_a_primary() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    h.sw.set_account_fallback("3", true).unwrap();
    h.sw.switch_to("3", false, false).unwrap();
    assert_eq!(active(&h), json!(3));
    h.stdout();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert_eq!(active(&h), json!(1));
}

#[test]
fn next_available_uses_the_fallback_when_every_primary_is_at_its_limit() {
    // The current account is over its own line (95% against the default 90).
    let h = live_fleet(3);
    h.sw.set_account_fallback("3", true).unwrap();
    answer_usage(&h, &[("1", pct(95.0)), ("2", pct(100.0)), ("3", pct(10.0))]);
    h.stdout();
    strategy(&h, "next-available");
    let out = h.stdout();
    assert!(out.contains("Skipping Account-2 (at 5h/7d limit)"));
    assert!(out.contains("using fallback Account-3"), "{out}");
    assert_eq!(active(&h), json!(3));
}

#[test]
fn next_available_stays_under_its_line_rather_than_take_the_fallback() {
    let h = live_fleet(3);
    h.sw.set_account_fallback("3", true).unwrap();
    answer_usage(&h, &[("1", pct(20.0)), ("2", pct(100.0)), ("3", pct(10.0))]);
    strategy(&h, "next-available");
    assert!(
        h.stdout()
            .contains("All other accounts are at their 5h/7d limit")
    );
    assert_eq!(active(&h), json!(1));
}

#[test]
fn next_available_skips_an_exhausted_fallback_too() {
    let h = live_fleet(3);
    h.sw.set_account_fallback("3", true).unwrap();
    answer_usage(
        &h,
        &[("1", pct(100.0)), ("2", pct(100.0)), ("3", pct(100.0))],
    );
    let payload =
        h.sw.switch(Some("next-available"), true, NO_MODELS, None)
            .unwrap()
            .unwrap();
    assert_eq!(payload["reason"], "candidates-exhausted");
    assert_eq!(
        payload["warnings"],
        json!([
            "Skipped Account-2 (at 5h/7d limit)",
            "Skipped Account-3 (at 5h/7d limit)"
        ])
    );
}

#[test]
fn next_available_prefers_a_primary_with_room_over_the_fallback() {
    let h = live_fleet(3);
    h.sw.set_account_fallback("2", true).unwrap();
    answer_usage(&h, &[("1", pct(95.0)), ("2", pct(0.0)), ("3", pct(50.0))]);
    strategy(&h, "next-available");
    assert_eq!(active(&h), json!(3));
}

#[test]
fn fresh_machine_passes_over_a_preferred_fallback() {
    let h = fresh_fleet(2);
    h.sw.set_account_fallback("1", true).unwrap();
    h.stdout();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert!(h.stdout().contains("Skipping Account-1 (fallback)"));
    assert_eq!(active(&h), json!(2));
}

#[test]
fn fresh_machine_activates_a_fallback_when_nothing_else_is_usable() {
    let h = fresh_fleet(2);
    h.sw.set_account_fallback("1", true).unwrap();
    h.sw.set_account_disabled("2", true).unwrap();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert_eq!(active(&h), json!(1));
}

#[test]
fn fresh_machine_walks_primaries_before_fallbacks() {
    let h = fresh_fleet(3);
    break_slot(&h, "1", &email(1), false, true);
    h.sw.set_account_fallback("2", true).unwrap();
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert_eq!(active(&h), json!(3));
}

#[test]
fn switch_to_a_fallback_is_always_allowed() {
    let h = live_fleet(2);
    answer_usage(&h, &[]);
    h.sw.set_account_fallback("2", true).unwrap();
    let payload = h.sw.switch_to("2", true, false).unwrap().unwrap();
    assert_eq!(payload["switched"], true);
    assert_eq!(payload["strategy"], "direct");
    assert_eq!(active(&h), json!(2));
}

// -- switch_to -----------------------------------------------------------------

#[test]
fn switch_to_by_number_email_and_alias() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    h.sw.switch_to("2", false, false).unwrap();
    assert_eq!(active(&h), json!(2));
    h.sw.switch_to(&email(3), false, false).unwrap();
    assert_eq!(active(&h), json!(3));
    h.sw.set_alias("1", "home").unwrap();
    h.sw.switch_to("HOME", false, false).unwrap();
    assert_eq!(active(&h), json!(1));
}

#[test]
fn switch_to_rejects_an_invalid_identifier_and_an_unknown_account() {
    let h = live_fleet(2);
    assert!(matches!(
        h.sw.switch_to("not an email", false, false).unwrap_err(),
        Error::Validation(m) if m == "Invalid account identifier: not an email"
    ));
    assert!(matches!(
        h.sw.switch_to("9", false, false).unwrap_err(),
        Error::AccountNotFound(_)
    ));
    assert!(matches!(
        h.sw.switch_to("nobody@example.test", false, false)
            .unwrap_err(),
        Error::AccountNotFound(_)
    ));
}

#[test]
fn switch_to_missing_credentials_actionable_error() {
    let h = live_fleet(2);
    break_slot(&h, "2", &email(2), false, true);
    let err = h.sw.switch_to("2", false, false).unwrap_err();
    assert!(
        matches!(&err, Error::Switch(m) if m.contains("has no stored credentials")),
        "{err}"
    );
    assert_eq!(active(&h), json!(1));
    assert!(live_creds(&h).contains("sk-live-1"), "nothing live changed");
}

#[test]
fn switch_to_missing_config_actionable_error() {
    let h = live_fleet(2);
    break_slot(&h, "2", &email(2), true, false);
    let err = h.sw.switch_to("2", false, false).unwrap_err();
    assert!(
        matches!(&err, Error::Switch(m) if m.contains("has no stored config backup")),
        "{err}"
    );
    assert!(live_creds(&h).contains("sk-live-1"));
}

#[test]
fn switch_to_an_ambiguous_email_asks_which_slot() {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.init();
    h.seed(1, "same@example.test");
    h.seed(2, "same@example.test");
    let mut data = h.seq();
    data["accounts"]["2"]["organizationUuid"] = json!("org-2");
    data["accounts"]["2"]["organizationName"] = json!("Org Two");
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    h.make_live("same@example.test", 1);
    answer_usage(&h, &[]);

    h.input().push("7");
    h.sw.switch_to("same@example.test", false, false).unwrap();
    let out = h.stdout();
    assert!(out.contains("Multiple accounts found for 'same@example.test':"));
    assert!(out.contains("[personal]") && out.contains("[Org Two]"));
    assert!(out.contains("Cancelled"));
    assert_eq!(active(&h), json!(1));

    h.input().push("2");
    h.sw.switch_to("same@example.test", false, false).unwrap();
    assert_eq!(active(&h), json!(2));

    // JSON mode never prompts: the resolver's error lists the slots.
    let err =
        h.sw.switch_to("same@example.test", true, false)
            .unwrap_err();
    assert!(matches!(err, Error::Config(_)), "{err}");
}

/// Slot 1 holds a freshly imported login that differs from the (stale) live
/// one (`_post_import_state`).
fn post_import() -> Harness {
    let h = live_fleet(2);
    answer_usage(&h, &[]);
    h.sw.write_account_credentials("1", &email(1), IMPORTED_1)
        .unwrap();
    h
}

const IMPORTED_1: &str =
    r#"{"claudeAiOauth": {"accessToken": "sk-imported-1", "refreshToken": "rt-imported-1"}}"#;

#[test]
fn switch_to_current_slot_is_noop_preserving_backup() {
    let h = post_import();
    let live_before = live_creds(&h);
    assert!(h.sw.switch_to("1", false, false).unwrap().is_none());
    assert_eq!(h.sw.read_account_credentials("1", &email(1)), IMPORTED_1);
    assert_eq!(live_creds(&h), live_before);
    let out = h.stdout();
    assert!(out.contains("Already on") && out.contains("Account-1"));
    assert!(out.contains("cswap --switch-to 1 --force"));
}

#[test]
fn switch_to_current_slot_json_is_already_active() {
    let h = post_import();
    let payload = h.sw.switch_to("1", true, false).unwrap().unwrap();
    assert_eq!(payload["switched"], false);
    assert_eq!(payload["reason"], "already-active");
    assert_eq!(payload["strategy"], "direct");
    assert_eq!(
        payload["message"],
        "Already on Account-1 (account-1@example.test)"
    );
}

#[test]
fn force_self_activation_restores_imported_creds() {
    let h = post_import();
    assert!(h.sw.switch_to("1", false, true).unwrap().is_none());
    assert_eq!(live_creds(&h), IMPORTED_1);
    assert_eq!(h.sw.read_account_credentials("1", &email(1)), IMPORTED_1);
    assert_eq!(active(&h), json!(1));
    assert!(h.stdout().contains("Activated"));
    // The stale live login was kept in a safety copy.
    assert_eq!(h.sw.list_unclaimed_credentials().len(), 1);
}

#[test]
fn force_self_activation_json_is_activated() {
    let h = post_import();
    let payload = h.sw.switch_to("1", true, true).unwrap().unwrap();
    assert_eq!(payload["switched"], false);
    assert_eq!(payload["reason"], "activated");
    assert_eq!(
        payload["message"],
        "Activated Account-1 (account-1@example.test) from stored backup"
    );
}

#[test]
fn force_cross_slot_skips_backup_of_current() {
    let h = post_import();
    let payload = h.sw.switch_to("2", true, true).unwrap().unwrap();
    assert_eq!(payload["reason"], "switched");
    assert_eq!(h.sw.read_account_credentials("1", &email(1)), IMPORTED_1);
    let live: Value = serde_json::from_str(&live_creds(&h)).unwrap();
    assert_eq!(live["claudeAiOauth"]["accessToken"], "sk-2");
    assert_eq!(active(&h), json!(2));
}

#[test]
fn switch_to_refuses_inside_a_session_shell() {
    let h = Harness::with_env(crate::Platform::Linux, |env| {
        let dir = crate::paths::backup_root(&env).join("sessions").join("1-x");
        env.with_var("CLAUDE_CONFIG_DIR", dir.as_os_str())
    });
    h.on_profile(|_| None);
    h.fleet(2);
    std::fs::create_dir_all(h.sw.backup_dir.join("sessions").join("1-x")).unwrap();
    let err = h.sw.switch_to("2", false, false).unwrap_err();
    assert!(matches!(err, Error::Switch(m) if m.contains("session profile")));
}

#[test]
fn switch_to_from_an_unmanaged_live_account() {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.write_sequence(&sample_sequence_data());
    h.mock_claude_config();
    h.sw.write_credentials(r#"{"claudeAiOauth": {"accessToken": "sk-x"}}"#)
        .unwrap();
    h.sw.write_account_credentials(
        "2",
        "account2@example.com",
        r#"{"claudeAiOauth": {"accessToken": "sk-2"}}"#,
    )
    .unwrap();
    h.sw.write_account_config(
        "2",
        "account2@example.com",
        r#"{"oauthAccount": {"emailAddress": "account2@example.com", "accountUuid": "uuid-2"}}"#,
    )
    .unwrap();
    let result = h.sw.switch_to("2", true, false).unwrap().unwrap();
    assert_eq!(result["switched"], true);
    assert_eq!(
        result["from"],
        json!({"number": null, "email": "test@example.com"})
    );
    assert_eq!(result["to"]["number"], 2);
    // The unmanaged live login was kept in a safety copy.
    assert_eq!(h.sw.list_unclaimed_credentials().len(), 1);
}

#[test]
fn switch_to_an_ambiguous_email_in_json_names_the_slots() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data_with_org());
    h.mock_claude_config();
    let err = h.sw.switch_to("user@example.com", true, false).unwrap_err();
    assert!(
        matches!(&err, Error::Config(m) if m.contains("ambiguous")),
        "{err}"
    );
}

#[test]
fn switch_to_an_unknown_alias_is_not_found_not_invalid() {
    let h = live_fleet(2);
    h.sw.set_alias("1", "work").unwrap();
    let err = h.sw.switch_to("nosuchalias", false, false).unwrap_err();
    // Not an email and not an alias: the identifier itself is invalid.
    assert!(matches!(err, Error::Validation(_)), "{err}");
}

#[test]
fn explicit_switch_to_a_disabled_slot_still_works() {
    let h = live_fleet(2);
    answer_usage(&h, &[]);
    h.sw.set_account_disabled("2", true).unwrap();
    h.sw.switch_to("2", false, false).unwrap();
    assert_eq!(active(&h), json!(2));
}

#[test]
fn switch_after_an_upgrade_does_not_add_a_duplicate() {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.write_sequence(&sample_sequence_data_pre_v06());
    std::fs::write(
        h.home.join(".claude.json"),
        pyjson::dumps(&json!({"oauthAccount": {"emailAddress": "user@example.com",
            "accountUuid": "user-uuid-1234", "organizationUuid": "org-uuid-live",
            "organizationName": "Live Org"}})),
    )
    .unwrap();
    h.sw.write_credentials(r#"{"claudeAiOauth": {"accessToken": "test-token"}}"#)
        .unwrap();
    h.sw.write_account_credentials(
        "2",
        "other@example.com",
        r#"{"claudeAiOauth": {"accessToken": "token-2"}}"#,
    )
    .unwrap();
    h.sw.write_account_config(
        "2",
        "other@example.com",
        r#"{"oauthAccount": {"emailAddress": "other@example.com", "accountUuid": "other-uuid-5678"}}"#,
    )
    .unwrap();
    answer_usage(&h, &[]);
    h.sw.switch(None, false, NO_MODELS, None).unwrap();
    assert_eq!(h.seq()["accounts"].as_object().unwrap().len(), 2);
    assert!(!h.stdout().to_lowercase().contains("automatically added"));
    assert_eq!(active(&h), json!(2));
}

// -- switch history --------------------------------------------------------------

#[test]
fn a_manual_switch_is_recorded_with_its_fallback_flags() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    h.sw.set_account_fallback("3", true).unwrap();
    h.sw.switch_to("3", true, false).unwrap();
    // A no-op switch onto the active account records nothing.
    h.sw.switch_to("3", true, false).unwrap();
    let records = crate::switch_history::read(&h.sw.backup_dir);
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.trigger, "manual");
    assert_eq!((r.from.as_deref(), r.to.as_str()), (Some("1"), "3"));
    assert_eq!(r.to_email, email(3));
    assert!(r.to_fallback && !r.from_fallback);

    let named =
        h.sw.with_switch_reason("at-limit", Some("why".into()), || {
            h.sw.switch_to("2", true, false)
        })
        .unwrap();
    assert_eq!(named.unwrap()["switched"], true);
    let records = crate::switch_history::read(&h.sw.backup_dir);
    assert_eq!(records[1].trigger, "at-limit");
    assert_eq!(records[1].detail.as_deref(), Some("why"));
    assert!(records[1].from_fallback && !records[1].to_fallback);
}

#[test]
fn status_and_list_json_carry_the_fallback_summary_only_with_a_fallback_account() {
    let h = live_fleet(3);
    answer_usage(&h, &[]);
    let status = h.sw.status(true).unwrap().unwrap();
    assert!(status.get("fallback").is_none());
    let list = h.sw.list_accounts(false, true, None).unwrap().unwrap();
    assert!(list.get("fallback").is_none());

    h.sw.set_account_fallback("3", true).unwrap();
    h.sw.switch_to("3", true, false).unwrap();
    let status = h.sw.status(true).unwrap().unwrap();
    let fb = &status["fallback"];
    assert_eq!(fb["active"], true);
    assert!(fb["since"].is_string());
    assert_eq!(fb["last7dSeconds"], 0);
    assert_eq!(fb["entries7d"], 1);
    let list = h.sw.list_accounts(false, true, None).unwrap().unwrap();
    assert_eq!(list["fallback"], *fb);

    h.sw.switch_to("1", true, false).unwrap();
    let status = h.sw.status(true).unwrap().unwrap();
    assert_eq!(status["fallback"]["active"], false);
    assert_eq!(status["fallback"]["since"], Value::Null);
}
