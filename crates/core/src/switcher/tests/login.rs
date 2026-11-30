//! `cswap login`. Ports `test_login_account.py`. Python patches
//! `signin.run`; here [`Harness::on_signin`] returns the sign-in. Python
//! replaces `_activate_stored_login` with a mock in the live-renewal cases;
//! here the real activation runs and its effects are asserted.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::locking::FileLock;
use crate::signin::{SignIn, SignInOptions};
use crate::switcher::login::LoginRequest;
use crate::switcher::testkit::*;
use crate::usage_store::{FetchRecord, Identities};
use crate::{Error, pyjson};

type Acct = (&'static str, &'static str, &'static str);
const A: Acct = ("a@example.com", "org-a", "u-a");
const B: Acct = ("b@example.com", "org-b", "u-b");
const C: Acct = ("c@example.com", "org-c", "u-c");

fn creds(tag: &str) -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": format!("sk-ant-oat01-{tag}"), "refreshToken": format!("rt-{tag}"),
        "expiresAt": 99_999_999_999_000_i64}}))
}

fn account((email, org, uuid): Acct) -> Value {
    json!({"emailAddress": email, "accountUuid": uuid, "organizationUuid": org,
        "organizationName": if org.is_empty() { String::new() } else { format!("{org} name") }})
}

fn sign_in(a: Acct, tag: &str) -> SignIn {
    let acc = account(a);
    SignIn {
        email: a.0.into(),
        organization_uuid: a.1.into(),
        organization_name: acc["organizationName"].as_str().unwrap().into(),
        account_uuid: a.2.into(),
        credentials: creds(tag),
        config: pyjson::dumps(&json!({"oauthAccount": acc})),
    }
}

/// `_switcher`: live login `live`, slots `stored`.
fn setup(live: Option<Acct>, stored: &[(i64, Acct)]) -> Harness {
    let h = Harness::new();
    h.on_profile(|_| None);
    h.init();
    if let Some(l) = live {
        std::fs::write(
            h.home.join(".claude.json"),
            pyjson::dumps(&json!({"oauthAccount": account(l), "numStartups": 7})),
        )
        .unwrap();
    }
    let mut data = h.seq();
    for (num, a) in stored {
        let n = num.to_string();
        data["accounts"].as_object_mut().unwrap().insert(
            n.clone(),
            json!({"email": a.0, "uuid": a.2, "organizationUuid": a.1,
                "organizationName": format!("{} name", a.1), "added": "2026-01-01T00:00:00Z"}),
        );
        data["sequence"].as_array_mut().unwrap().push(json!(num));
        h.sw.write_account_credentials(&n, a.0, &creds(&format!("old{num}")))
            .unwrap();
        h.sw.write_account_config(
            &n,
            a.0,
            &pyjson::dumps(&json!({"oauthAccount": account(*a)})),
        )
        .unwrap();
        if live.is_some_and(|l| (l.0, l.1) == (a.0, a.1)) {
            data.insert("activeAccountNumber".into(), json!(num));
        }
    }
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    h
}

/// Answer the sign-in with `result`; returns the options it was run with.
fn answering(h: &Harness, result: Option<SignIn>) -> Arc<Mutex<Vec<SignInOptions>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    h.on_signin(move |opts| {
        s.lock().unwrap().push(opts.clone());
        Ok(result.clone())
    });
    seen
}

fn login(h: &Harness, result: Option<SignIn>, identifier: Option<&str>) -> crate::Result<()> {
    answering(h, result);
    h.sw.login_account(&LoginRequest {
        identifier,
        ..Default::default()
    })
}

fn stored(h: &Harness, num: &str, email: &str) -> String {
    h.sw.read_account_credentials(num, email)
}

/// Strike `num`'s stored login dead.
fn kill(h: &Harness, num: &str, a: Acct) {
    let ids: Identities = [(num.to_owned(), (a.0.to_owned(), a.1.to_owned()))].into();
    let claims =
        h.sw.usage_store()
            .reserve(&[num], &ids, false, false, &[] as &[&str])
            .unwrap();
    let rec = FetchRecord {
        error: Some("invalid_grant".into()),
        struck_fp: crate::oauth::credential_fingerprint(&stored(h, num, a.0)),
        ..Default::default()
    };
    h.sw.usage_store()
        .record(&[(num.to_owned(), rec)].into(), &ids, Some(&claims), None)
        .unwrap();
    assert!(h.sw.slot_token_dead(num, a.0).unwrap());
}

#[test]
fn a_new_account_gets_the_next_slot_and_is_not_activated() {
    let h = setup(Some(A), &[(1, A)]);
    let live_before = std::fs::read(h.home.join(".claude.json")).unwrap();
    login(&h, Some(sign_in(B, "new")), None).unwrap();
    let rec = h.record("2");
    assert_eq!(rec["email"], "b@example.com");
    assert_eq!(rec["uuid"], "u-b");
    assert_eq!(rec["organizationUuid"], "org-b");
    assert_eq!(h.seq()["sequence"], json!([1, 2]));
    assert_eq!(stored(&h, "2", "b@example.com"), creds("new"));
    let cfg: Value =
        serde_json::from_str(&h.sw.read_account_config("2", "b@example.com").unwrap()).unwrap();
    assert_eq!(cfg["oauthAccount"]["emailAddress"], "b@example.com");
    assert_eq!(h.seq()["activeAccountNumber"], 1);
    assert_eq!(
        std::fs::read(h.home.join(".claude.json")).unwrap(),
        live_before
    );
    let out = h.stdout();
    assert!(out.contains("Added") && out.contains("Account 2"));
    assert!(out.contains("still signed in as a@example.com"));
    assert!(out.contains("cswap switch 2"));
}

#[test]
fn a_new_account_with_no_live_login_says_how_to_start_using_it() {
    let h = setup(None, &[]);
    login(&h, Some(sign_in(B, "new")), None).unwrap();
    assert_eq!(h.record("1")["email"], "b@example.com");
    assert!(h.seq()["activeAccountNumber"].is_null());
    let out = h.stdout();
    assert!(out.contains("Claude Code is not signed in") && out.contains("cswap switch 1"));
}

#[test]
fn the_same_address_in_another_organization_is_a_new_account() {
    let h = setup(Some(A), &[(1, A)]);
    login(
        &h,
        Some(sign_in(("a@example.com", "org-other", "u-a2"), "new")),
        None,
    )
    .unwrap();
    assert_eq!(h.record("2")["organizationUuid"], "org-other");
    assert_eq!(stored(&h, "1", "a@example.com"), creds("old1"));
}

#[test]
fn an_alias_is_set_and_one_another_account_holds_stores_nothing() {
    let h = setup(Some(A), &[(1, A)]);
    answering(&h, Some(sign_in(B, "new")));
    h.sw.login_account(&LoginRequest {
        alias: Some("Spare"),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(h.record("2")["alias"], "spare");

    let h = setup(Some(A), &[(1, A)]);
    h.sw.set_alias("1", "taken").unwrap();
    answering(&h, Some(sign_in(B, "new")));
    let err =
        h.sw.login_account(&LoginRequest {
            alias: Some("taken"),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)));
    assert!(h.seq()["accounts"].get("2").is_none());
}

#[test]
fn the_email_hint_is_passed_and_the_link_is_left_to_the_person() {
    let h = setup(Some(A), &[(1, A)]);
    let seen = answering(&h, Some(sign_in(B, "new")));
    h.sw.login_account(&LoginRequest {
        email: Some("b@example.com"),
        sso: true,
        ..Default::default()
    })
    .unwrap();
    let opts = seen.lock().unwrap()[0].clone();
    assert_eq!(opts.email.as_deref(), Some("b@example.com"));
    assert!(opts.sso && !opts.open_browser);
    assert!(h.stdout().contains("Open the link below"));

    let h = setup(Some(A), &[(1, A)]);
    answering(&h, Some(sign_in(B, "new")));
    h.sw.login_account(&LoginRequest {
        open_browser: true,
        ..Default::default()
    })
    .unwrap();
    assert!(!h.stdout().contains("Open the link below"));
}

#[test]
fn the_instruction_names_the_account_being_signed_in_again() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    login(&h, Some(sign_in(B, "new")), Some("2")).unwrap();
    assert!(h.stdout().contains("sign in as b@example.com"));
}

#[test]
fn a_sign_in_as_another_address_than_asked_stores_nothing() {
    let h = setup(Some(A), &[(1, A)]);
    answering(&h, Some(sign_in(C, "new")));
    let err =
        h.sw.login_account(&LoginRequest {
            email: Some("B@example.com"),
            ..Default::default()
        })
        .unwrap_err();
    assert!(
        matches!(err, Error::SignIn(m) if m.contains("not B@example.com") && m.contains("private window"))
    );
    assert!(h.seq()["accounts"].get("2").is_none());
}

#[test]
fn a_cancelled_sign_in_changes_nothing() {
    let h = setup(Some(A), &[(1, A)]);
    let before = h.sequence_bytes();
    login(&h, None, None).unwrap();
    assert_eq!(h.sequence_bytes(), before);
    assert!(h.stdout().to_lowercase().contains("cancelled"));
}

#[test]
fn a_healthy_stored_login_is_left_alone() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    login(&h, Some(sign_in(B, "new")), None).unwrap();
    assert_eq!(stored(&h, "2", "b@example.com"), creds("old2"));
    let out = h.stdout();
    assert!(out.contains("Already saved") && out.contains("Account 2"));
    assert!(out.contains("private window") && out.contains("cswap login 2"));
}

#[test]
fn a_dead_stored_login_is_replaced() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    h.sw.set_alias("2", "spare").unwrap();
    kill(&h, "2", B);
    login(&h, Some(sign_in(B, "new")), None).unwrap();
    assert_eq!(stored(&h, "2", "b@example.com"), creds("new"));
    assert!(!h.sw.slot_token_dead("2", "b@example.com").unwrap());
    assert_eq!(h.record("2")["alias"], "spare");
    assert_eq!(h.seq()["activeAccountNumber"], 1);
    assert!(h.stdout().contains("Updated credentials"));
}

#[test]
fn naming_the_account_replaces_even_a_healthy_login_and_prefills_its_address() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    let seen = answering(&h, Some(sign_in(B, "new")));
    h.sw.login_account(&LoginRequest {
        identifier: Some("2"),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(stored(&h, "2", "b@example.com"), creds("new"));
    assert_eq!(
        seen.lock().unwrap()[0].email.as_deref(),
        Some("b@example.com")
    );
}

#[test]
fn naming_an_account_and_signing_in_as_another_stores_nothing() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    let err = login(&h, Some(sign_in(C, "new")), Some("2")).unwrap_err();
    assert!(
        matches!(&err, Error::SignIn(m) if m.contains("Account 2 is b@example.com") && m.contains("c@example.com"))
    );
    assert_eq!(stored(&h, "2", "b@example.com"), creds("old2"));
    assert_eq!(h.seq()["accounts"].as_object().unwrap().len(), 2);
}

#[test]
fn an_account_can_be_named_by_alias() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    h.sw.set_alias("2", "spare").unwrap();
    login(&h, Some(sign_in(B, "new")), Some("spare")).unwrap();
    assert_eq!(stored(&h, "2", "b@example.com"), creds("new"));
}

#[test]
fn an_address_that_now_belongs_to_another_account_stores_nothing() {
    for named in [Some("2"), None] {
        let h = setup(Some(A), &[(1, A), (2, B)]);
        let err = login(
            &h,
            Some(sign_in(("b@example.com", "org-b", "u-b-recreated"), "new")),
            named,
        )
        .unwrap_err();
        assert!(
            matches!(&err, Error::SignIn(m) if m.contains("account ids differ") && m.contains("cswap remove 2"))
        );
        assert_eq!(stored(&h, "2", "b@example.com"), creds("old2"));
        assert_eq!(h.record("2")["uuid"], "u-b");
    }
}

#[test]
fn a_slot_without_an_account_id_gets_the_one_that_came_back() {
    let h = setup(Some(A), &[(1, A), (2, ("b@example.com", "org-b", ""))]);
    login(&h, Some(sign_in(B, "new")), Some("2")).unwrap();
    assert_eq!(stored(&h, "2", "b@example.com"), creds("new"));
    assert_eq!(h.record("2")["uuid"], "u-b");
}

#[test]
fn a_failed_roster_write_leaves_the_slot_with_the_login_it_had() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    let seq_file = h.sw.sequence_file.clone();
    h.inject(move |f| match f {
        crate::switcher::Fault::WriteJson { path } if path == seq_file => {
            Err(injected("disk full"))
        }
        _ => Ok(()),
    });
    assert!(login(&h, Some(sign_in(B, "new")), Some("2")).is_err());
    h.heal();
    assert_eq!(stored(&h, "2", "b@example.com"), creds("old2"));
}

#[test]
fn the_named_account_moved_during_the_sign_in_is_reported() {
    let h = setup(Some(A), &[(1, A), (2, B), (3, C)]);
    let other = h.switcher();
    let other = Arc::new(other);
    let o = other.clone();
    h.on_signin(move |_| {
        o.swap_accounts("2", "3").unwrap();
        Ok(Some(sign_in(B, "new")))
    });
    let err =
        h.sw.login_account(&LoginRequest {
            identifier: Some("2"),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(&err, Error::SignIn(m) if m.contains("removed or moved")));
    assert_eq!(stored(&h, "3", "b@example.com"), creds("old2"));
}

#[test]
fn a_slot_that_changed_hands_during_the_sign_in_is_not_replaced() {
    let h = setup(Some(A), &[(1, A), (2, B), (3, C)]);
    let other = Arc::new(h.switcher());
    let o = other.clone();
    h.on_signin(move |_| {
        o.swap_accounts("2", "3").unwrap();
        Ok(Some(sign_in(C, "new")))
    });
    let err =
        h.sw.login_account(&LoginRequest {
            identifier: Some("2"),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(&err, Error::SignIn(m) if m.contains("Account 2 is b@example.com")));
    assert_eq!(stored(&h, "2", "c@example.com"), creds("old3"));
}

#[test]
fn the_store_runs_under_the_account_lock() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    let lock_file = h.sw.lock_file.clone();
    let env = h.env.clone();
    let held = Arc::new(Mutex::new(Vec::new()));
    let seen = held.clone();
    // The kept-or-replace decision reads the dead mark; the stash write
    // stands in as the probe point under the lock.
    h.inject(move |f| {
        if let crate::switcher::Fault::WriteAccountCredentials { .. } = f {
            let free = FileLock::acquire(&env, &lock_file, std::time::Duration::ZERO).unwrap();
            seen.lock().unwrap().push(free.is_none());
        }
        Ok(())
    });
    login(&h, Some(sign_in(B, "new")), Some("2")).unwrap();
    assert_eq!(*held.lock().unwrap(), vec![true]);
}

#[test]
fn the_live_account_without_a_slot_is_left_to_add() {
    let h = setup(Some(B), &[(1, A)]);
    login(&h, Some(sign_in(B, "new")), None).unwrap();
    assert!(h.seq()["accounts"].get("2").is_none());
    let out = h.stdout();
    assert!(out.contains("Claude Code is signed in as now") && out.contains("cswap add"));
}

#[test]
fn the_live_account_with_a_healthy_login_is_left_alone() {
    let h = setup(Some(A), &[(1, A)]);
    login(&h, Some(sign_in(A, "new")), None).unwrap();
    assert_eq!(stored(&h, "1", "a@example.com"), creds("old1"));
    assert!(h.stdout().contains("Already saved"));
}

#[test]
fn renewing_the_live_account_rewrites_the_live_login_from_the_slot() {
    let h = setup(Some(A), &[(1, A)]);
    h.sw.write_credentials(&creds("live-old")).unwrap();
    login(&h, Some(sign_in(A, "new")), Some("1")).unwrap();
    assert_eq!(stored(&h, "1", "a@example.com"), creds("new"));
    assert_eq!(h.sw.read_credentials().unwrap(), creds("new"));
    let live: Value =
        serde_json::from_str(&std::fs::read_to_string(h.home.join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(live["oauthAccount"]["emailAddress"], "a@example.com");
    assert_eq!(live["numStartups"], 7);
    assert_eq!(h.seq()["activeAccountNumber"], json!(1));
    assert!(h.stdout().contains("Claude Code now uses the new login"));
    // The replaced live login was kept in a safety copy.
    assert_eq!(h.sw.list_unclaimed_credentials().len(), 1);
}

#[test]
fn a_dead_live_account_is_repaired_without_naming_it() {
    let h = setup(Some(A), &[(1, A)]);
    h.sw.write_credentials(&creds("live-old")).unwrap();
    kill(&h, "1", A);
    login(&h, Some(sign_in(A, "new")), None).unwrap();
    assert_eq!(stored(&h, "1", "a@example.com"), creds("new"));
    assert_eq!(h.sw.read_credentials().unwrap(), creds("new"));
}

#[test]
fn a_failed_activation_says_the_slot_was_updated_and_what_to_run() {
    let h = setup(Some(A), &[(1, A)]);
    h.sw.write_credentials(&creds("live-old")).unwrap();
    h.inject(|f| match f {
        crate::switcher::Fault::WriteCredentials => Err(injected("busy.")),
        _ => Ok(()),
    });
    let err = login(&h, Some(sign_in(A, "new")), Some("1")).unwrap_err();
    assert!(
        matches!(&err, Error::Switch(m) if m.contains("stored login was updated")
            && m.contains("cswap switch 1 --force") && m.contains("busy.")),
        "{err}"
    );
    h.heal();
    assert_eq!(stored(&h, "1", "a@example.com"), creds("new"));
    assert_eq!(h.sw.read_credentials().unwrap(), creds("live-old"));
}

#[test]
fn a_switch_right_after_renewing_the_live_account_finds_both_in_step() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    h.sw.write_credentials(&creds("live-old")).unwrap();
    login(&h, Some(sign_in(A, "new")), Some("1")).unwrap();
    h.sw.switch_to("2", false, false).unwrap();
    let slot: Value = serde_json::from_str(&stored(&h, "1", "a@example.com")).unwrap();
    assert_eq!(slot["claudeAiOauth"]["refreshToken"], "rt-new");
    assert_eq!(h.seq()["activeAccountNumber"], json!(2));
    let live: Value =
        serde_json::from_str(&std::fs::read_to_string(h.home.join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(live["oauthAccount"]["emailAddress"], "b@example.com");
}

#[test]
fn a_switch_made_while_the_browser_was_open_is_left_standing() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    h.sw.write_credentials(&creds("old1")).unwrap();
    // The person switches to 2 before the sign-in returns.
    let other = h.switcher();
    other.hooks.set_profile(Arc::new(|_| None));
    other.switch_to("2", false, false).unwrap();
    h.stdout();
    login(&h, Some(sign_in(A, "new")), Some("1")).unwrap();
    assert_eq!(stored(&h, "1", "a@example.com"), creds("new"));
    assert_eq!(h.seq()["activeAccountNumber"], json!(2));
    let out = h.stdout();
    assert!(out.contains("Updated credentials"), "{out}");
    assert!(!out.contains("now uses the new login"));
}

#[test]
fn a_live_login_under_another_account_id_is_not_rewritten() {
    let h = setup(Some(("a@example.com", "org-a", "u-a-other")), &[(1, A)]);
    h.sw.write_credentials(&creds("live-other")).unwrap();
    login(&h, Some(sign_in(A, "new")), Some("1")).unwrap();
    assert_eq!(stored(&h, "1", "a@example.com"), creds("new"));
    assert_eq!(h.sw.read_credentials().unwrap(), creds("live-other"));
}

#[test]
fn a_roster_write_that_fails_while_renewing_the_live_account() {
    for (failing_write, slot_after) in [(1, "old1"), (2, "new")] {
        let h = setup(Some(A), &[(1, A)]);
        h.sw.write_credentials(&creds("live-old")).unwrap();
        let seq_file = h.sw.sequence_file.clone();
        let mut writes = 0;
        h.inject(move |f| match f {
            crate::switcher::Fault::WriteJson { path } if path == seq_file => {
                writes += 1;
                if writes == failing_write {
                    Err(injected("disk full"))
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        });
        let err = login(&h, Some(sign_in(A, "new")), Some("1")).unwrap_err();
        h.heal();
        assert!(err.to_string().contains("disk full"), "{err}");
        assert_eq!(stored(&h, "1", "a@example.com"), creds(slot_after));
        assert_eq!(h.sw.read_credentials().unwrap(), creds("live-old"));
        if failing_write == 2 {
            assert!(
                matches!(&err, Error::Switch(m) if m.contains("stored login was updated")
                    && m.contains("cswap switch 1 --force")),
                "{err}"
            );
        } else {
            assert!(matches!(err, Error::Io(_)), "{err}");
        }
    }
}

#[test]
fn a_credential_that_is_another_accounts_is_refused() {
    let h = setup(Some(A), &[(1, A)]);
    h.on_profile(|_| {
        Some(crate::oauth::Identity {
            uuid: "u-z".into(),
            email: Some("z@example.com".into()),
            organization_uuid: Some("org-z".into()),
        })
    });
    assert!(login(&h, Some(sign_in(B, "new")), None).is_err());
    assert!(h.seq()["accounts"].get("2").is_none());
}

#[test]
fn refusals_before_signing_in() {
    let h = setup(Some(A), &[(1, A)]);
    h.on_signin(|_| panic!("must not sign in"));
    let both = LoginRequest {
        identifier: Some("1"),
        email: Some("a@example.com"),
        ..Default::default()
    };
    assert!(
        matches!(h.sw.login_account(&both), Err(Error::Validation(m)) if m.contains("--email cannot be combined"))
    );
    let bad = LoginRequest {
        email: Some("nope"),
        ..Default::default()
    };
    assert!(matches!(
        h.sw.login_account(&bad),
        Err(Error::Validation(_))
    ));

    h.sw.add_account_from_token("sk-ant-api03-k", None, None, false)
        .unwrap();
    h.sw.add_account_from_token("sk-ant-oat01-t", None, None, false)
        .unwrap();
    let key = LoginRequest {
        identifier: Some("2"),
        ..Default::default()
    };
    assert!(matches!(h.sw.login_account(&key), Err(Error::Validation(m)) if m.contains("API key")));
    let token = LoginRequest {
        identifier: Some("3"),
        ..Default::default()
    };
    assert!(
        matches!(h.sw.login_account(&token), Err(Error::Validation(m)) if m.contains("added from a token"))
    );
}

#[test]
fn an_account_removed_during_the_sign_in_is_reported() {
    let h = setup(Some(A), &[(1, A), (2, B)]);
    let other = Arc::new(h.switcher());
    let o = other.clone();
    h.on_signin(move |_| {
        o.remove_account("2", true).unwrap();
        Ok(Some(sign_in(B, "new")))
    });
    let err =
        h.sw.login_account(&LoginRequest {
            identifier: Some("2"),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(&err, Error::SignIn(m) if m.contains("removed or moved")));
    assert!(h.seq()["accounts"].get("2").is_none());
}
