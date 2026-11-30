//! Ports `tests/test_transfer.py`. Each Python test that patched `Path.home`
//! to a second home builds a second [`Harness`]; `capsys` is the harness's
//! captured console, `sys.stdin` a byte slice.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;
use crate::Platform;
use crate::json_output::{AccountRow, account_row};
use crate::oauth::{UsageOutcome, epoch_secs};
use crate::session::session_dir_for;
use crate::switcher::testkit::Harness;
use crate::usage_store::{Decision, FetchRecord, UsageEntry};

fn sample_creds() -> Value {
    json!({"accessToken": "tok-1", "refreshToken": "rtok-1", "expiresAt": 9999})
}

fn sample_config() -> Value {
    json!({"oauthAccount": {
        "emailAddress": "user@example.com", "accountUuid": "acct-uuid",
        "organizationUuid": "org-uuid", "organizationName": "Acme"}})
}

/// `_linux_switcher`: directories and an empty roster.
fn linux() -> Harness {
    let h = Harness::new();
    h.init();
    h
}

#[derive(Default)]
struct Seed<'a> {
    org_uuid: &'a str,
    org_name: &'a str,
    creds: Option<Value>,
    config: Option<Value>,
    alias: Option<&'a str>,
}

/// `_seed_account`: backups plus the roster record.
fn seed_with(h: &Harness, num: i64, email: &str, s: Seed<'_>) {
    let creds = s.creds.unwrap_or_else(|| {
        let mut c = sample_creds();
        c["_marker"] = email.into();
        c
    });
    let config = s.config.unwrap_or_else(|| {
        json!({"oauthAccount": {
            "emailAddress": email, "accountUuid": format!("acct-{num}"),
            "organizationUuid": s.org_uuid, "organizationName": s.org_name}})
    });
    let n = num.to_string();
    h.sw.write_account_credentials(&n, email, &pyjson::dumps(&creds))
        .unwrap();
    h.sw.write_account_config(&n, email, &pyjson::dumps(&config))
        .unwrap();
    let mut data = h.sw.get_sequence_data().unwrap().unwrap_or_else(|| {
        json!({"activeAccountNumber": null, "lastUpdated": "", "sequence": [], "accounts": {}})
            .as_object()
            .unwrap()
            .clone()
    });
    let mut record = json!({
        "email": email, "uuid": format!("acct-{num}"),
        "organizationUuid": s.org_uuid, "organizationName": s.org_name,
        "added": "2024-01-01T00:00:00Z",
    });
    if let Some(alias) = s.alias {
        record["alias"] = alias.into();
    }
    data["accounts"]
        .as_object_mut()
        .unwrap()
        .insert(n.clone(), record);
    let seq = data["sequence"].as_array_mut().unwrap();
    if !seq.iter().any(|v| v.as_i64() == Some(num)) {
        seq.push(num.into());
        seq.sort_by_key(|v| v.as_i64().unwrap_or(i64::MAX));
    }
    if data["activeAccountNumber"].is_null() {
        data.insert("activeAccountNumber".into(), num.into());
    }
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
}

fn seed(h: &Harness, num: i64, email: &str) {
    seed_with(h, num, email, Seed::default());
}

fn seed_org(h: &Harness, num: i64, email: &str, org_uuid: &str, org_name: &str) {
    seed_with(
        h,
        num,
        email,
        Seed {
            org_uuid,
            org_name,
            ..Default::default()
        },
    );
}

fn set_active(h: &Harness, active: Value) {
    let mut data = h.seq();
    data.insert("activeAccountNumber".into(), active);
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
}

fn path_of(h: &Harness, name: &str) -> PathBuf {
    h.home.join(name)
}

fn export(h: &Harness, out: &Path) {
    export_accounts(&h.sw, out.to_str().unwrap(), None, false).unwrap();
}

fn export_one(h: &Harness, out: &Path, account: &str) {
    export_accounts(&h.sw, out.to_str().unwrap(), Some(account), false).unwrap();
}

fn try_import(h: &Harness, file: &Path, force: bool) -> Result<()> {
    import_accounts(&h.sw, file.to_str().unwrap(), &mut std::io::empty(), force)
}

fn import(h: &Harness, file: &Path, force: bool) {
    try_import(h, file, force).unwrap();
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn write_json(path: &Path, v: &Value) {
    std::fs::write(path, pyjson::dumps(v)).unwrap();
}

fn transfer_msg(r: Result<()>) -> String {
    match r {
        Err(Error::Transfer(m)) => m,
        other => panic!("expected a TransferError, got {other:?}"),
    }
}

fn backup(h: &Harness, num: &str, email: &str) -> String {
    h.sw.read_account_credentials(num, email)
}

fn marker(h: &Harness, num: &str, email: &str) -> Value {
    serde_json::from_str::<Value>(&backup(h, num, email)).unwrap()["_marker"].clone()
}

fn ident(num: &str, email: &str, org: &str) -> Identities {
    [(num.to_owned(), (email.to_owned(), org.to_owned()))].into()
}

fn entry(h: &Harness, num: &str, email: &str, org: &str) -> UsageEntry {
    h.sw.usage_store()
        .entries::<&str>(&ident(num, email, org), &[])
        .remove(num)
        .unwrap()
}

fn strike(h: &Harness, num: &str, email: &str, org: &str, error: &str, fp: Option<String>) {
    let outcomes: BTreeMap<String, FetchRecord> = [(
        num.to_owned(),
        FetchRecord {
            error: Some(error.into()),
            struck_fp: fp,
            ..Default::default()
        },
    )]
    .into();
    h.sw.usage_store()
        .record(&outcomes, &ident(num, email, org), None, None)
        .unwrap();
}

/// A slot's stored-backup fingerprint.
fn stored_fp(h: &Harness, num: &str, email: &str) -> String {
    credential_fingerprint(&backup(h, num, email)).unwrap()
}

/// Register this process as a live session-mode instance of the slot.
fn make_live_session(h: &Harness, num: &str, email: &str) -> PathBuf {
    let dir = session_dir_for(&h.sw.backup_dir, num, email);
    let pid = std::process::id();
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(
        dir.join("sessions").join(format!("{pid}.json")),
        pyjson::dumps(&json!({"pid": pid})),
    )
    .unwrap();
    std::fs::write(dir.join(".credentials.json"), "pre-import creds").unwrap();
    dir
}

/// Answer the post-switch list offline.
fn offline(h: &Harness) {
    h.on_profile(|_| None);
    h.on_usage(|_, _| UsageOutcome::default());
}

// -- round trip ---------------------------------------------------------------

#[test]
fn export_import_round_trip() {
    let src = linux();
    seed_org(&src, 1, "alice@example.com", "org-a", "Org A");
    seed(&src, 2, "bob@example.com");
    let out = path_of(&src, "backup.cswap");
    export(&src, &out);

    let envelope = read_json(&out);
    assert_eq!(envelope["version"], 1);
    assert_eq!(envelope["encrypted"], false);
    assert_eq!(envelope["exportedFrom"], "linux");
    assert_eq!(envelope["swapVersion"], SWAP_VERSION);
    let emails: Vec<&str> = envelope["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["email"].as_str().unwrap())
        .collect();
    assert_eq!(emails, ["alice@example.com", "bob@example.com"]);

    let dst = linux();
    import(&dst, &out, false);
    let seq = dst.seq();
    let mut keys: Vec<&String> = seq["accounts"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["1", "2"]);
    assert_eq!(seq["accounts"]["1"]["email"], "alice@example.com");
    assert_eq!(seq["accounts"]["1"]["organizationUuid"], "org-a");
    assert_eq!(marker(&dst, "1", "alice@example.com"), "alice@example.com");
}

#[test]
fn active_state_carried_but_not_applied() {
    let src = linux();
    seed(&src, 1, "a@example.com");
    seed(&src, 2, "b@example.com");
    set_active(&src, json!(2));
    let out = path_of(&src, "backup.cswap");
    export(&src, &out);
    assert_eq!(read_json(&out)["activeAccountNumber"], 2);

    let dst = linux();
    seed(&dst, 9, "local@example.com");
    set_active(&dst, json!(9));
    import(&dst, &out, false);
    assert_eq!(dst.seq()["activeAccountNumber"], 9);
}

// -- aliases ------------------------------------------------------------------

#[test]
fn alias_round_trips() {
    let src = linux();
    seed_with(
        &src,
        1,
        "alice@example.com",
        Seed {
            alias: Some("dev"),
            ..Default::default()
        },
    );
    seed(&src, 2, "bob@example.com");
    let out = path_of(&src, "backup.cswap");
    export(&src, &out);
    let envelope = read_json(&out);
    assert_eq!(envelope["accounts"][0]["alias"], "dev");
    assert!(envelope["accounts"][1].get("alias").is_none());

    let dst = linux();
    import(&dst, &out, false);
    assert_eq!(dst.record("1")["alias"], "dev");
    assert!(!dst.record("2").contains_key("alias"));
}

#[test]
fn import_alias_collision_with_local_drops_and_warns() {
    let src = linux();
    seed_with(
        &src,
        1,
        "alice@example.com",
        Seed {
            alias: Some("dev"),
            ..Default::default()
        },
    );
    let out = path_of(&src, "backup.cswap");
    export(&src, &out);

    let dst = linux();
    seed_with(
        &dst,
        9,
        "existing@example.com",
        Seed {
            alias: Some("dev"),
            ..Default::default()
        },
    );
    import(&dst, &out, false);

    assert_eq!(dst.record("9")["alias"], "dev");
    let seq = dst.seq();
    let (_, alice) = seq["accounts"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, a)| a["email"] == "alice@example.com")
        .unwrap();
    assert!(alice.get("alias").is_none());
    assert!(
        dst.stderr()
            .contains("alias 'dev' for alice@example.com already used")
    );
}

#[test]
fn import_reexport_of_same_account_keeps_own_alias() {
    let src = linux();
    let dev = || Seed {
        alias: Some("dev"),
        ..Default::default()
    };
    seed_with(&src, 1, "alice@example.com", dev());
    let out = path_of(&src, "backup.cswap");
    export(&src, &out);

    let dst = linux();
    seed_with(&dst, 1, "alice@example.com", dev());
    import(&dst, &out, true);
    assert_eq!(dst.record("1")["alias"], "dev");
}

#[test]
fn import_duplicate_alias_within_export_rejected() {
    let src = linux();
    seed_with(
        &src,
        1,
        "alice@example.com",
        Seed {
            alias: Some("dev"),
            ..Default::default()
        },
    );
    seed(&src, 2, "bob@example.com");
    let out = path_of(&src, "backup.cswap");
    export(&src, &out);
    let mut envelope = read_json(&out);
    for acc in envelope["accounts"].as_array_mut().unwrap() {
        acc["alias"] = "dev".into();
    }
    write_json(&out, &envelope);

    let dst = linux();
    assert!(transfer_msg(try_import(&dst, &out, false)).contains("duplicate alias"));
}

#[test]
fn import_invalid_alias_format_rejected() {
    let src = linux();
    seed(&src, 1, "alice@example.com");
    let out = path_of(&src, "backup.cswap");
    export(&src, &out);
    let mut envelope = read_json(&out);
    envelope["accounts"][0]["alias"] = "123".into();
    write_json(&out, &envelope);

    let dst = linux();
    assert!(transfer_msg(try_import(&dst, &out, false)).contains("invalid alias"));
}

// -- selective export ---------------------------------------------------------

#[test]
fn export_single_by_number() {
    let h = linux();
    seed(&h, 1, "a@example.com");
    seed(&h, 2, "b@example.com");
    let out = path_of(&h, "one.cswap");
    export_one(&h, &out, "2");
    let envelope = read_json(&out);
    assert_eq!(envelope["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(envelope["accounts"][0]["email"], "b@example.com");
}

#[test]
fn export_single_by_email() {
    let h = linux();
    seed(&h, 1, "a@example.com");
    seed(&h, 2, "b@example.com");
    let out = path_of(&h, "one.cswap");
    export_one(&h, &out, "a@example.com");
    assert_eq!(read_json(&out)["accounts"][0]["email"], "a@example.com");
}

#[test]
fn export_unknown_number_raises() {
    let h = linux();
    seed(&h, 1, "a@example.com");
    let r = export_accounts(
        &h.sw,
        path_of(&h, "x").to_str().unwrap(),
        Some("999"),
        false,
    );
    assert!(transfer_msg(r).contains("account not found"));
}

#[test]
fn export_no_accounts_raises() {
    let h = linux();
    let r = export_accounts(&h.sw, path_of(&h, "x").to_str().unwrap(), None, false);
    assert!(transfer_msg(r).contains("no accounts to export"));
}

// -- conflict policy ----------------------------------------------------------

#[test]
fn skip_when_account_exists_without_force() {
    let h = linux();
    seed_org(&h, 1, "alice@example.com", "org-a", "");
    let out = path_of(&h, "b.cswap");
    export(&h, &out);
    import(&h, &out, false);
    assert!(h.stderr().contains("Skipped alice@example.com"));
    let seq = h.seq();
    let keys: Vec<&String> = seq["accounts"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["1"]);
}

#[test]
fn force_overwrites_existing_slot_in_place() {
    // --force updates the local matching slot, not the exported slot number.
    let h = linux();
    seed_org(&h, 3, "alice@example.com", "org-a", "Org A");
    let out = path_of(&h, "alice.cswap");
    export_one(&h, &out, "3");
    let mut envelope = read_json(&out);
    envelope["accounts"][0]["number"] = 1.into();
    envelope["accounts"][0]["credentials"]["_marker"] = "ALICE_NEW".into();
    write_json(&out, &envelope);
    seed(&h, 1, "bob@example.com");
    let bob_before = backup(&h, "1", "bob@example.com");

    import(&h, &out, true);

    assert!(h.stderr().contains("Overwrote alice@example.com (slot 3)"));
    assert_eq!(marker(&h, "3", "alice@example.com"), "ALICE_NEW");
    assert_eq!(backup(&h, "1", "bob@example.com"), bob_before);
    assert_eq!(h.record("1")["email"], "bob@example.com");
    assert_eq!(h.record("3")["email"], "alice@example.com");
}

#[test]
fn import_over_live_login_hints_force_activation() {
    let h = linux();
    seed_org(&h, 1, "alice@example.com", "org-a", "Org A");
    write_json(
        &h.home.join(".claude.json"),
        &json!({"oauthAccount": {"emailAddress": "alice@example.com", "accountUuid": "acct-1",
            "organizationUuid": "org-a", "organizationName": "Org A"}}),
    );
    write_json(
        &h.home.join(".claude").join(".credentials.json"),
        &json!({"claudeAiOauth": {"accessToken": "sk-stale-live"}}),
    );
    let out = path_of(&h, "alice.cswap");
    export(&h, &out);
    import(&h, &out, true);

    let err = h.stderr();
    assert!(err.contains("alice@example.com is your current live login"));
    assert!(err.contains("cswap --switch-to 1 --force"));
}

#[test]
fn import_without_matching_live_login_prints_no_hint() {
    let h = linux();
    seed_org(&h, 1, "alice@example.com", "org-a", "Org A");
    write_json(
        &h.home.join(".claude.json"),
        &json!({"oauthAccount": {"emailAddress": "bob@example.com", "accountUuid": "acct-bob"}}),
    );
    let out = path_of(&h, "alice.cswap");
    export(&h, &out);
    import(&h, &out, true);
    assert!(!h.stderr().contains("current live login"));
}

#[test]
fn slot_allocation_when_exported_slot_taken() {
    let src = linux();
    seed(&src, 1, "alice@example.com");
    let out = path_of(&src, "a.cswap");
    export(&src, &out);

    let dst = linux();
    seed(&dst, 1, "bob@example.com");
    import(&dst, &out, false);
    assert_eq!(dst.record("1")["email"], "bob@example.com");
    assert_eq!(dst.record("2")["email"], "alice@example.com");
}

// -- cross platform -----------------------------------------------------------

#[test]
fn export_macos_keychain_import_linux_files() {
    let mac = Harness::on(Platform::MacOs);
    mac.init();
    seed_org(&mac, 1, "alice@example.com", "org-a", "");
    assert!(
        !mac.sw
            .credentials_dir
            .join(".creds-1-alice@example.com.enc")
            .exists(),
        "premise: the macOS backup lives in the Keychain"
    );
    let out = path_of(&mac, "x.cswap");
    export(&mac, &out);
    assert_eq!(read_json(&out)["exportedFrom"], "macos");

    let dst = linux();
    import(&dst, &out, false);
    assert!(
        dst.sw
            .credentials_dir
            .join(".creds-1-alice@example.com.enc")
            .exists()
    );
}

// -- validation ---------------------------------------------------------------

fn envelope_for(email: Value, number: Value) -> Value {
    json!({
        "version": 1, "exportedAt": "2026-01-01T00:00:00Z", "exportedFrom": "linux",
        "swapVersion": "0.0.0", "encrypted": false,
        "activeAccountNumber": if number.is_i64() { number.clone() } else { Value::Null },
        "accounts": [{
            "number": number, "email": email, "uuid": "u",
            "organizationUuid": "", "organizationName": "",
            "added": "2024-01-01T00:00:00Z",
            "credentials": sample_creds(), "config": sample_config(),
        }],
    })
}

fn good_envelope() -> Value {
    envelope_for("user@example.com".into(), 1.into())
}

/// Import `envelope` written to a file; the TransferError message.
fn refused(h: &Harness, envelope: &Value) -> String {
    let f = path_of(h, "bad.cswap");
    write_json(&f, envelope);
    transfer_msg(try_import(h, &f, false))
}

#[test]
fn path_traversal_email_rejected() {
    let h = linux();
    let msg = refused(&h, &envelope_for("../../evil".into(), 1.into()));
    assert!(msg.contains("invalid or missing email"), "{msg}");
    assert!(msg.contains("'../../evil'"), "{msg}");
    assert!(!h.home.parent().unwrap().join(".creds-1-..").exists());
}

#[test]
fn bad_slot_numbers_rejected() {
    for number in [json!(-1), json!(0), json!("../"), json!(1.0), json!(true)] {
        let h = linux();
        let msg = refused(&h, &envelope_for("user@example.com".into(), number.clone()));
        assert!(msg.contains("invalid slot number"), "{number}: {msg}");
    }
}

#[test]
fn missing_or_wrong_version_rejected() {
    let h = linux();
    let mut env = good_envelope();
    env.as_object_mut().unwrap().remove("version");
    let msg = refused(&h, &env);
    assert!(msg.contains("unsupported export version: None"), "{msg}");
    env["version"] = 2.into();
    assert!(refused(&h, &env).contains("unsupported export version: 2"));
}

#[test]
fn encrypted_flag_rejected() {
    let h = linux();
    let mut env = good_envelope();
    env["encrypted"] = true.into();
    assert!(refused(&h, &env).contains("encrypted exports are not supported"));
}

#[test]
fn malformed_top_level_json_rejected() {
    let h = linux();
    let f = path_of(&h, "bad.cswap");
    std::fs::write(&f, "{not json").unwrap();
    assert!(transfer_msg(try_import(&h, &f, false)).contains("not valid JSON"));
    std::fs::write(&f, "[]").unwrap();
    assert!(transfer_msg(try_import(&h, &f, false)).contains("must be a JSON object"));
}

#[test]
fn credentials_garbage_string_rejected() {
    let h = linux();
    let mut env = good_envelope();
    env["accounts"][0]["credentials"] = "a string".into();
    assert!(refused(&h, &env).contains("must be a raw sk-ant-"));
}

#[test]
fn credentials_non_object_non_string_rejected() {
    let h = linux();
    let mut env = good_envelope();
    env["accounts"][0]["credentials"] = json!([1, 2, 3]);
    assert!(refused(&h, &env).contains("must be a JSON object"));
}

#[test]
fn string_fields_reject_non_string_types() {
    for field in ["organizationUuid", "organizationName", "uuid", "added"] {
        for (bad, name) in [
            (json!(["a", "b"]), "list"),
            (json!({"x": 1}), "dict"),
            (json!(42), "int"),
        ] {
            let h = linux();
            let mut env = good_envelope();
            env["accounts"][0][field] = bad;
            let msg = refused(&h, &env);
            assert_eq!(
                msg,
                format!("{field} for user@example.com must be a string, got {name}")
            );
            assert!(h.seq()["accounts"].as_object().unwrap().is_empty());
        }
    }
}

#[test]
fn missing_file_rejected() {
    let h = linux();
    let msg = transfer_msg(try_import(&h, &path_of(&h, "nope.cswap"), false));
    assert!(msg.contains("not found"));
}

#[test]
fn still_encrypted_file_rejected() {
    // The head of a real `gpg -c` payload: invalid UTF-8 at byte 0.
    let h = linux();
    let blob = path_of(&h, "backup.cswap.gpg");
    std::fs::write(
        &blob,
        b"\x8c\x0d\x04\x09\x03\x02\xff\xd8\xab\x12\x00\xff\xfe",
    )
    .unwrap();
    assert!(transfer_msg(try_import(&h, &blob, false)).contains("decrypt"));
}

#[test]
fn directory_source_rejected() {
    let h = linux();
    let dir = path_of(&h, "backups");
    std::fs::create_dir(&dir).unwrap();
    assert!(transfer_msg(try_import(&h, &dir, false)).contains("not a directory"));
}

#[test]
fn directory_destination_rejected() {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    let dir = path_of(&h, "backups");
    std::fs::create_dir(&dir).unwrap();
    let r = export_accounts(&h.sw, dir.to_str().unwrap(), None, false);
    assert!(transfer_msg(r).contains("not a directory"));
}

#[test]
fn tilde_paths_expand_to_the_home() {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    export_accounts(&h.sw, "~/tilde.cswap", None, false).unwrap();
    assert!(h.home.join("tilde.cswap").exists());
    import_accounts(&h.sw, "~/tilde.cswap", &mut std::io::empty(), false).unwrap();
    assert!(h.stderr().contains("Skipped alice@example.com"));
}

// -- pipe mode ----------------------------------------------------------------

#[test]
fn export_to_stdout_writes_only_json() {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    export_accounts(&h.sw, "-", None, false).unwrap();
    let env: Value = serde_json::from_str(&h.stdout()).unwrap();
    assert_eq!(env["version"], 1);
    assert_eq!(env["accounts"][0]["email"], "alice@example.com");
    assert!(!h.stderr().contains("Exported"));
}

#[test]
fn import_from_stdin() {
    let mut env = good_envelope();
    env["accounts"][0]["email"] = "alice@example.com".into();
    let h = linux();
    let text = pyjson::dumps(&env);
    import_accounts(&h.sw, "-", &mut text.as_bytes(), false).unwrap();
    assert_eq!(h.record("1")["email"], "alice@example.com");
}

#[test]
fn import_from_stdin_rejects_binary() {
    let h = linux();
    let mut bytes: &[u8] = b"\x8c\x0d\x04\x09\x03\x02\xff\xd8\xab\x12\x00\xff\xfe";
    let r = import_accounts(&h.sw, "-", &mut bytes, false);
    assert!(transfer_msg(r).contains("decrypt"));
}

// -- empty home ---------------------------------------------------------------

#[test]
fn import_into_empty_home_initializes_sequence() {
    let src = linux();
    seed(&src, 1, "alice@example.com");
    let out = path_of(&src, "x.cswap");
    export(&src, &out);

    let dst = Harness::new();
    assert!(!dst.sw.sequence_file.exists());
    import(&dst, &out, false);
    assert_eq!(dst.record("1")["email"], "alice@example.com");
}

// -- file permissions ---------------------------------------------------------

#[cfg(unix)]
#[test]
fn export_file_is_0600() {
    use std::os::unix::fs::PermissionsExt;
    let h = linux();
    seed(&h, 1, "alice@example.com");
    let out = path_of(&h, "x.cswap");
    export(&h, &out);
    let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[cfg(unix)]
#[test]
fn export_onto_a_symlink_replaces_the_link_not_its_target() {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    let decoy = path_of(&h, "decoy.txt");
    std::fs::write(&decoy, "decoy").unwrap();
    let out = path_of(&h, "x.cswap");
    std::os::unix::fs::symlink(&decoy, &out).unwrap();

    export(&h, &out);

    assert!(!out.is_symlink());
    assert!(
        std::fs::read_to_string(&out)
            .unwrap()
            .contains("\"accounts\"")
    );
    assert_eq!(std::fs::read_to_string(&decoy).unwrap(), "decoy");
}

// -- validate every account before writing ------------------------------------

#[test]
fn malformed_later_account_does_not_partial_write() {
    let h = linux();
    let mut env = good_envelope();
    env["accounts"][0]["email"] = "alice@example.com".into();
    let mut evil = env["accounts"][0].clone();
    evil["number"] = 2.into();
    evil["email"] = "../../evil".into();
    env["accounts"].as_array_mut().unwrap().push(evil);

    assert!(refused(&h, &env).contains("invalid or missing email"));
    assert!(h.seq()["accounts"].as_object().unwrap().is_empty());
    let leaked = |dir: &Path| {
        std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .any(|e| e.file_name().to_string_lossy().contains("alice"))
            })
            .unwrap_or(false)
    };
    assert!(!leaked(&h.sw.credentials_dir));
    assert!(!leaked(&h.sw.configs_dir));
}

#[test]
fn duplicate_account_in_export_rejected() {
    let h = linux();
    let mut env = good_envelope();
    env["accounts"][0]["email"] = "alice@example.com".into();
    let mut dup = env["accounts"][0].clone();
    dup["number"] = 2.into();
    env["accounts"].as_array_mut().unwrap().push(dup);
    assert_eq!(
        refused(&h, &env),
        "duplicate account in export: alice@example.com (org=personal)"
    );
}

// -- clean-home activation ----------------------------------------------------

/// Alice at 1, Bob at 2, slot 2 recorded active; exported.
fn seed_and_export() -> (Harness, PathBuf) {
    let src = linux();
    seed(&src, 1, "alice@example.com");
    seed(&src, 2, "bob@example.com");
    set_active(&src, json!(2));
    let out = path_of(&src, "backup.cswap");
    export(&src, &out);
    (src, out)
}

#[test]
fn switch_to_after_import_activates_target() {
    let (_src, out) = seed_and_export();
    let dst = linux();
    offline(&dst);
    import(&dst, &out, false);
    let config_path = dst.sw.claude_config_path();
    assert!(!config_path.exists());

    dst.sw.switch_to("1", false, false).unwrap();

    assert_eq!(
        read_json(&config_path)["oauthAccount"]["emailAddress"],
        "alice@example.com"
    );
    let live = read_json(&dst.home.join(".claude").join(".credentials.json"));
    assert_eq!(live["_marker"], "alice@example.com");
    assert_eq!(dst.seq()["activeAccountNumber"], 1);
}

#[test]
fn switch_rotate_after_import_uses_active_from_envelope() {
    let (_src, out) = seed_and_export();
    let dst = linux();
    offline(&dst);
    import(&dst, &out, false);
    assert_eq!(dst.seq()["activeAccountNumber"], 2);
    let config_path = dst.sw.claude_config_path();
    assert!(!config_path.exists());

    dst.sw.switch::<&str>(None, false, &[], None).unwrap();

    assert_eq!(
        read_json(&config_path)["oauthAccount"]["emailAddress"],
        "bob@example.com"
    );
    assert_eq!(dst.seq()["activeAccountNumber"], 2);
}

#[test]
fn import_preserves_existing_active_account() {
    let (_src, out) = seed_and_export();
    let dst = linux();
    seed(&dst, 5, "local@example.com");
    set_active(&dst, json!(5));
    import(&dst, &out, false);
    assert_eq!(dst.seq()["activeAccountNumber"], 5);
}

#[test]
fn active_seeded_to_resolved_slot_not_envelope_slot() {
    let (_src, out) = seed_and_export();
    let dst = linux();
    seed(&dst, 2, "local@example.com");
    set_active(&dst, Value::Null);

    import(&dst, &out, false);

    let seq = dst.seq();
    assert_eq!(seq["accounts"]["2"]["email"], "local@example.com");
    let (bob_slot, _) = seq["accounts"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, a)| a["email"] == "bob@example.com")
        .unwrap();
    assert_ne!(bob_slot, "2");
    assert_eq!(seq["activeAccountNumber"], bob_slot.parse::<i64>().unwrap());
}

#[test]
fn clean_switch_preserves_existing_local_config() {
    let (_src, out) = seed_and_export();
    let dst = linux();
    offline(&dst);
    let config_path = dst.sw.claude_config_path();
    write_json(
        &config_path,
        &json!({
            "tipsHistory": {"shown": ["welcome"]},
            "projects": {"/path/to/project": {"mcpServers": {"memory": {"type": "stdio"}}}},
            "userID": "local-user-id",
            "numStartups": 42,
        }),
    );
    import(&dst, &out, false);
    dst.sw.switch_to("1", false, false).unwrap();

    let merged = read_json(&config_path);
    assert_eq!(merged["tipsHistory"], json!({"shown": ["welcome"]}));
    assert_eq!(
        merged["projects"]["/path/to/project"]["mcpServers"],
        json!({"memory": {"type": "stdio"}})
    );
    assert_eq!(merged["userID"], "local-user-id");
    assert_eq!(merged["numStartups"], 42);
    assert_eq!(merged["oauthAccount"]["emailAddress"], "alice@example.com");
}

#[test]
fn clean_switch_fallback_when_local_config_malformed() {
    let (_src, out) = seed_and_export();
    let dst = linux();
    offline(&dst);
    let config_path = dst.sw.claude_config_path();
    std::fs::write(&config_path, "{not valid json").unwrap();
    import(&dst, &out, false);
    dst.sw.switch_to("1", false, false).unwrap();
    assert_eq!(
        read_json(&config_path)["oauthAccount"]["emailAddress"],
        "alice@example.com"
    );
}

#[test]
fn a_valid_empty_config_is_spliced_not_called_unparseable() {
    let (_src, out) = seed_and_export();
    let dst = linux();
    offline(&dst);
    let config_path = dst.sw.claude_config_path();
    std::fs::write(&config_path, "{}").unwrap();
    import(&dst, &out, false);
    dst.sw.switch_to("1", false, false).unwrap();

    assert_eq!(
        read_json(&config_path)["oauthAccount"]["emailAddress"],
        "alice@example.com"
    );
    let salvaged = std::fs::read_dir(config_path.parent().unwrap())
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains(".unreadable-"));
    assert!(
        !salvaged,
        "a valid empty config was salvaged as unparseable"
    );
}

#[test]
fn active_seeded_when_envelope_active_was_skipped() {
    let (_src, out) = seed_and_export();
    let dst = linux();
    seed(&dst, 7, "bob@example.com");
    set_active(&dst, Value::Null);
    import(&dst, &out, false);
    let seq = dst.seq();
    assert_eq!(seq["accounts"]["7"]["email"], "bob@example.com");
    assert_eq!(seq["activeAccountNumber"], 7);
}

// -- slim and full payloads ---------------------------------------------------

fn bloated_config() -> Value {
    json!({
        "oauthAccount": {"emailAddress": "alice@example.com", "accountUuid": "acct-uuid",
            "organizationUuid": "org-a", "organizationName": "Acme"},
        "userID": "host-machine-identity",
        "anonymousId": "anon-host-id",
        "projects": {"/Users/host/repo": {}},
        "tipsHistory": {"welcome": 1, "shift-enter": 5},
        "cachedGrowthBookFeatures": {"flag-a": true, "flag-b": false},
        "appleTerminalBackupPath": "/Users/host/Library/Preferences/x.plist.bak",
        "numStartups": 42,
    })
}

fn seed_alice(h: &Harness, creds: Option<Value>, config: Option<Value>) {
    seed_with(
        h,
        1,
        "alice@example.com",
        Seed {
            org_uuid: "org-a",
            creds,
            config,
            ..Default::default()
        },
    );
}

#[test]
fn default_export_strips_non_oauth_keys() {
    let h = linux();
    seed_alice(&h, None, Some(bloated_config()));
    let out = path_of(&h, "slim.cswap");
    export(&h, &out);
    let cfg = read_json(&out)["accounts"][0]["config"].clone();
    let keys: Vec<&String> = cfg.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["oauthAccount"]);
    assert_eq!(cfg["oauthAccount"]["emailAddress"], "alice@example.com");
}

#[test]
fn full_export_preserves_all_keys() {
    let h = linux();
    seed_alice(&h, None, Some(bloated_config()));
    let out = path_of(&h, "full.cswap");
    export_accounts(&h.sw, out.to_str().unwrap(), None, true).unwrap();
    assert_eq!(read_json(&out)["accounts"][0]["config"], bloated_config());
}

#[test]
fn export_missing_oauth_account_raises() {
    let h = linux();
    seed_alice(&h, None, Some(json!({"projects": {}, "userID": "x"})));
    let r = export_accounts(&h.sw, path_of(&h, "x").to_str().unwrap(), None, false);
    assert!(transfer_msg(r).contains("missing oauthAccount"));
}

#[test]
fn slim_export_round_trip_to_fresh_machine() {
    let src = linux();
    seed_alice(&src, None, Some(bloated_config()));
    let out = path_of(&src, "x.cswap");
    export(&src, &out);

    let dst = linux();
    offline(&dst);
    import(&dst, &out, false);
    dst.sw.switch_to("1", false, false).unwrap();

    let live = read_json(&dst.sw.claude_config_path());
    assert_eq!(live["oauthAccount"]["emailAddress"], "alice@example.com");
    assert_ne!(live.get("userID"), Some(&json!("host-machine-identity")));
    assert_ne!(live.get("anonymousId"), Some(&json!("anon-host-id")));
    assert!(live.get("appleTerminalBackupPath").is_none());
}

fn siblinged_creds() -> Value {
    json!({
        "claudeAiOauth": {"accessToken": "sk-live", "refreshToken": "rt-live"},
        "mcpOAuth": {"linear": {"refreshToken": "mcp-rt"}},
        "trustedDeviceToken": "device-token-a",
        "someFutureField": {"value": 1},
    })
}

#[test]
fn default_export_keeps_only_claude_ai_oauth() {
    let h = linux();
    seed_alice(&h, Some(siblinged_creds()), None);
    let out = path_of(&h, "slim.cswap");
    export(&h, &out);
    assert_eq!(
        read_json(&out)["accounts"][0]["credentials"],
        json!({"claudeAiOauth": {"accessToken": "sk-live", "refreshToken": "rt-live"}})
    );
}

#[test]
fn full_export_keeps_entire_credential_object() {
    let h = linux();
    seed_alice(&h, Some(siblinged_creds()), None);
    let out = path_of(&h, "full.cswap");
    export_accounts(&h.sw, out.to_str().unwrap(), None, true).unwrap();
    assert_eq!(
        read_json(&out)["accounts"][0]["credentials"],
        siblinged_creds()
    );
}

#[test]
fn legacy_shape_without_claude_ai_oauth_exports_verbatim() {
    let legacy = json!({"accessToken": "tok-legacy", "refreshToken": "rt-legacy"});
    let h = linux();
    seed_alice(&h, Some(legacy.clone()), None);
    let out = path_of(&h, "legacy.cswap");
    export(&h, &out);
    assert_eq!(read_json(&out)["accounts"][0]["credentials"], legacy);
}

#[test]
fn api_key_account_round_trips_as_a_raw_string() {
    let src = linux();
    let key = "sk-ant-api03-abcdef";
    src.sw
        .write_account_credentials("1", "keys@example.com", key)
        .unwrap();
    seed_with(&src, 2, "other@example.com", Seed::default());
    // Seed slot 1's record and config by hand around the raw key.
    src.sw
        .write_account_config(
            "1",
            "keys@example.com",
            &pyjson::dumps(&json!({"oauthAccount": {"emailAddress": "keys@example.com"}})),
        )
        .unwrap();
    let mut data = src.seq();
    data["accounts"].as_object_mut().unwrap().insert(
        "1".into(),
        json!({"email": "keys@example.com", "uuid": "", "organizationUuid": "",
               "organizationName": "", "added": "2024-01-01T00:00:00Z", "kind": "api_key"}),
    );
    src.sw.write_json(&src.sw.sequence_file, &data).unwrap();
    let out = path_of(&src, "keys.cswap");
    export_one(&src, &out, "1");
    let envelope = read_json(&out);
    assert_eq!(envelope["accounts"][0]["credentials"], key);
    assert_eq!(envelope["accounts"][0]["kind"], "api_key");

    let dst = linux();
    import(&dst, &out, false);
    assert_eq!(backup(&dst, "1", "keys@example.com"), key);
    assert_eq!(dst.record("1")["kind"], "api_key");
}

// -- export skips broken slots (issue #41) ------------------------------------

fn break_credentials(h: &Harness, num: i64, email: &str) {
    let _ = std::fs::remove_file(
        h.sw.credentials_dir
            .join(format!(".creds-{num}-{email}.enc")),
    );
}

fn break_config(h: &Harness, num: i64, email: &str) {
    let _ = std::fs::remove_file(
        h.sw.configs_dir
            .join(format!(".claude-config-{num}-{email}.json")),
    );
}

fn two_accounts() -> Harness {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    seed(&h, 2, "bob@example.com");
    h
}

fn exported_emails(v: &Value) -> Vec<String> {
    v["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["email"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn all_accounts_skips_missing_credentials_with_stderr_warning() {
    let h = two_accounts();
    break_credentials(&h, 1, "alice@example.com");
    let out = path_of(&h, "backup.cswap");
    export(&h, &out);
    assert_eq!(exported_emails(&read_json(&out)), ["bob@example.com"]);
    let err = h.stderr();
    assert!(err.contains("Skipping Account-1") && err.contains("alice@example.com"));
    assert!(!h.stdout().contains("Skipping Account-1"));
}

#[test]
fn all_accounts_skips_missing_config_with_stderr_warning() {
    let h = two_accounts();
    break_config(&h, 1, "alice@example.com");
    let out = path_of(&h, "backup.cswap");
    export(&h, &out);
    assert_eq!(exported_emails(&read_json(&out)), ["bob@example.com"]);
    assert!(h.stderr().contains("Skipping Account-1"));
}

#[test]
fn explicit_account_with_missing_credentials_hard_fails() {
    let h = two_accounts();
    break_credentials(&h, 1, "alice@example.com");
    match export_accounts(&h.sw, path_of(&h, "x").to_str().unwrap(), Some("1"), false) {
        Err(Error::CredentialRead(m)) => assert!(m.contains("no backup credentials")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn explicit_account_with_missing_config_hard_fails() {
    let h = two_accounts();
    break_config(&h, 1, "alice@example.com");
    match export_accounts(&h.sw, path_of(&h, "x").to_str().unwrap(), Some("1"), false) {
        Err(Error::Config(m)) => assert!(m.contains("no backup config")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn all_slots_broken_raises_transfer_error() {
    let h = two_accounts();
    break_credentials(&h, 1, "alice@example.com");
    break_credentials(&h, 2, "bob@example.com");
    let r = export_accounts(&h.sw, path_of(&h, "x").to_str().unwrap(), None, false);
    assert!(transfer_msg(r).contains("no exportable accounts"));
}

#[test]
fn skipped_active_slot_clears_envelope_active() {
    let h = two_accounts();
    set_active(&h, json!(1));
    break_credentials(&h, 1, "alice@example.com");
    let out = path_of(&h, "backup.cswap");
    export(&h, &out);
    let envelope = read_json(&out);
    assert_eq!(exported_emails(&envelope), ["bob@example.com"]);
    assert!(envelope["activeAccountNumber"].is_null());
}

#[test]
fn stdout_pipe_mode_keeps_stdout_pure_json() {
    let h = two_accounts();
    break_credentials(&h, 1, "alice@example.com");
    export_accounts(&h.sw, "-", None, false).unwrap();
    let envelope: Value = serde_json::from_str(&h.stdout()).unwrap();
    assert_eq!(exported_emails(&envelope), ["bob@example.com"]);
    assert!(h.stderr().contains("Skipping Account-1"));
}

#[test]
fn the_live_login_exports_from_the_live_store() {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    write_json(
        &h.home.join(".claude.json"),
        &json!({"oauthAccount": {"emailAddress": "alice@example.com", "accountUuid": "acct-1"},
                "userID": "here"}),
    );
    write_json(
        &h.home.join(".claude").join(".credentials.json"),
        &json!({"claudeAiOauth": {"accessToken": "sk-fresh-live"}}),
    );
    let out = path_of(&h, "x.cswap");
    export(&h, &out);
    let acc = &read_json(&out)["accounts"][0];
    assert_eq!(
        acc["credentials"],
        json!({"claudeAiOauth": {"accessToken": "sk-fresh-live"}})
    );
    assert!(acc["config"].get("userID").is_none());
}

// -- session-mode interaction -------------------------------------------------

fn reexport_with_marker(h: &Harness) -> PathBuf {
    let out = path_of(h, "alice.cswap");
    export_one(h, &out, "1");
    let mut env = read_json(&out);
    env["accounts"][0]["credentials"]["_marker"] = "NEW".into();
    write_json(&out, &env);
    out
}

#[test]
fn force_overwrite_invalidates_session_credentials() {
    let h = linux();
    seed_org(&h, 1, "alice@example.com", "org-a", "");
    let out = reexport_with_marker(&h);
    let dir = session_dir_for(&h.sw.backup_dir, "1", "alice@example.com");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".credentials.json"), "pre-import creds").unwrap();
    std::fs::write(dir.join(".claude.json"), r#"{"projects": {}}"#).unwrap();

    import(&h, &out, true);

    assert!(!dir.join(".credentials.json").exists());
    assert!(dir.join(".claude.json").exists());
}

#[test]
fn force_overwrite_warns_but_keeps_live_session() {
    let h = linux();
    seed_org(&h, 1, "alice@example.com", "org-a", "");
    let out = reexport_with_marker(&h);
    let dir = make_live_session(&h, "1", "alice@example.com");

    import(&h, &out, true);

    assert!(h.stderr().contains("has a live session-mode instance"));
    assert_eq!(
        std::fs::read_to_string(dir.join(".credentials.json")).unwrap(),
        "pre-import creds"
    );
    assert_eq!(marker(&h, "1", "alice@example.com"), "NEW");
}

// -- the dead-token quarantine ------------------------------------------------

/// Export slot 2 (bob) with its marker replaced by `marker`.
fn export_bob(h: &Harness, new_marker: Option<&str>) -> PathBuf {
    let out = path_of(h, "bob.cswap");
    export_one(h, &out, "2");
    if let Some(m) = new_marker {
        let mut env = read_json(&out);
        env["accounts"][0]["credentials"]["_marker"] = m.into();
        write_json(&out, &env);
    }
    out
}

#[test]
fn import_force_lifts_quarantine() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    strike(&h, "2", "bob@example.com", "", "invalid_grant", None);
    assert!(entry(&h, "2", "bob@example.com", "").token_dead(None));
    let out = export_bob(&h, Some("BOB_NEW"));

    import(&h, &out, true);

    let e = entry(&h, "2", "bob@example.com", "");
    assert!(!e.token_dead(None));
    assert_eq!(e.auth_dead_strikes, 0);
    assert_eq!(marker(&h, "2", "bob@example.com"), "BOB_NEW");
}

#[test]
fn force_import_of_the_byte_identical_struck_generation_lifts_the_quarantine() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    let fp = stored_fp(&h, "2", "bob@example.com");
    strike(
        &h,
        "2",
        "bob@example.com",
        "",
        "invalid_grant",
        Some(fp.clone()),
    );
    let e = entry(&h, "2", "bob@example.com", "");
    assert_eq!(e.struck_fingerprint.as_deref(), Some(fp.as_str()));
    assert!(e.token_dead(Some(&fp)));

    let out = export_bob(&h, None);
    import(&h, &out, true);

    let e = entry(&h, "2", "bob@example.com", "");
    assert_eq!(e.auth_dead_strikes, 0);
    assert_eq!(e.struck_fingerprint, None);
    assert!(!e.token_dead(Some(&fp)));
}

#[test]
fn reimport_after_removal_lifts_orphan_quarantine() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    strike(&h, "2", "bob@example.com", "", "invalid_grant", None);
    let out = export_bob(&h, None);
    // `cswap remove 2` without pruning usage.json.
    let mut data = h.seq();
    data["accounts"].as_object_mut().unwrap().remove("2");
    data.insert("sequence".into(), json!([]));
    h.sw.write_json(&h.sw.sequence_file, &data).unwrap();
    assert!(entry(&h, "2", "bob@example.com", "").token_dead(None));

    import(&h, &out, false);

    assert!(h.stderr().contains("Imported bob@example.com"));
    let e = entry(&h, "2", "bob@example.com", "");
    assert!(!e.token_dead(None));
    assert_eq!(e.auth_dead_strikes, 0);
}

#[test]
fn plain_import_replaces_quarantined_slot() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    strike(&h, "2", "bob@example.com", "", "invalid_grant", None);
    let out = export_bob(&h, Some("BOB_HEALED"));

    import(&h, &out, false);

    let err = h.stderr();
    assert!(err.contains("Replaced bob@example.com (slot 2 was quarantined: refresh token dead)"));
    assert!(err.contains("1 replaced (dead token)"));
    let e = entry(&h, "2", "bob@example.com", "");
    assert!(!e.token_dead(None));
    assert_eq!(e.auth_dead_strikes, 0);
    assert_eq!(marker(&h, "2", "bob@example.com"), "BOB_HEALED");
}

#[test]
fn a_healed_strike_does_not_license_a_plain_import_to_replace() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    strike(
        &h,
        "2",
        "bob@example.com",
        "",
        "invalid_grant",
        Some("sha256:someothergeneration".into()),
    );
    assert!(entry(&h, "2", "bob@example.com", "").token_dead(None));
    let fp = stored_fp(&h, "2", "bob@example.com");
    assert!(!entry(&h, "2", "bob@example.com", "").token_dead(Some(&fp)));
    assert!(!h.sw.slot_token_dead("2", "bob@example.com").unwrap());
    let out = export_bob(&h, Some("BOB_OVERWRITTEN"));

    import(&h, &out, false);

    assert!(h.stderr().contains("already exists, use --force"));
    assert_ne!(marker(&h, "2", "bob@example.com"), "BOB_OVERWRITTEN");
}

#[test]
fn the_heal_finds_the_row_of_an_org_scoped_account() {
    let h = linux();
    let org = "org-uuid-1234";
    seed_org(&h, 2, "bob@example.com", org, "");
    strike(&h, "2", "bob@example.com", org, "invalid_grant", None);
    assert!(entry(&h, "2", "bob@example.com", org).token_dead(None));
    assert!(h.sw.slot_token_dead("2", "bob@example.com").unwrap());
}

#[test]
fn import_heals_an_active_slot_struck_on_its_live_generation() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    let live = pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "sk-live", "refreshToken": "rt-live", "expiresAt": 9999999999000_i64}}));
    let newer_backup = pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "sk-bk", "refreshToken": "rt-bk", "expiresAt": 9999999999000_i64}}));
    write_json(
        &h.sw.claude_config_path(),
        &json!({"oauthAccount": {"emailAddress": "bob@example.com", "accountUuid": "acct-2",
            "organizationUuid": "", "organizationName": ""}}),
    );
    std::fs::write(h.home.join(".claude").join(".credentials.json"), &live).unwrap();
    h.sw.write_account_credentials("2", "bob@example.com", &newer_backup)
        .unwrap();
    strike(
        &h,
        "2",
        "bob@example.com",
        "",
        "invalid_grant",
        credential_fingerprint(&live),
    );
    let out = path_of(&h, "bob.cswap");
    export_one(&h, &out, "2");
    let mut env = read_json(&out);
    env["accounts"][0]["credentials"]["_marker"] = "BOB_HEALED".into();
    write_json(&out, &env);

    assert_eq!(h.sw.current_account_number().unwrap().as_deref(), Some("2"));
    assert!(h.sw.slot_token_dead("2", "bob@example.com").unwrap());

    import(&h, &out, false);

    assert!(h.stderr().contains("was quarantined: refresh token dead"));
}

#[test]
fn plain_import_skips_healthy_slot() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    let out = export_bob(&h, Some("BOB_NEW"));
    import(&h, &out, false);
    let err = h.stderr();
    assert!(err.contains("Skipped bob@example.com"));
    assert!(!err.contains("Replaced"));
    assert!(!err.contains("replaced (dead token)"));
    assert_eq!(marker(&h, "2", "bob@example.com"), "bob@example.com");
}

#[test]
fn plain_import_ignores_foreign_dead_row_on_slot() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    strike(&h, "2", "alice@example.com", "", "invalid_grant", None);
    assert!(!entry(&h, "2", "bob@example.com", "").token_dead(None));
    let out = export_bob(&h, Some("BOB_NEW"));
    import(&h, &out, false);
    let err = h.stderr();
    assert!(err.contains("Skipped bob@example.com"));
    assert!(!err.contains("Replaced"));
    assert_eq!(marker(&h, "2", "bob@example.com"), "bob@example.com");
}

#[test]
fn plain_import_heal_warns_about_live_session() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    strike(&h, "2", "bob@example.com", "", "invalid_grant", None);
    let out = export_bob(&h, None);
    let dir = make_live_session(&h, "2", "bob@example.com");

    import(&h, &out, false);

    let err = h.stderr();
    assert!(err.contains("has a live session-mode instance"));
    assert!(err.contains("Replaced bob@example.com"));
    assert_eq!(
        std::fs::read_to_string(dir.join(".credentials.json")).unwrap(),
        "pre-import creds"
    );
    assert!(!entry(&h, "2", "bob@example.com", "").token_dead(None));
}

#[test]
fn fresh_slot_import_creates_no_quarantine() {
    let src = linux();
    seed(&src, 2, "bob@example.com");
    let out = export_bob(&src, None);
    let dst = linux();
    import(&dst, &out, false);
    let e = entry(&dst, "2", "bob@example.com", "");
    assert!(!e.token_dead(None));
    assert_eq!(e.auth_dead_strikes, 0);
}

// -- a forced overwrite narrates the strike clear (issue #218) ----------------

#[test]
fn force_overwrite_names_the_same_condemned_generation() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    let fp = stored_fp(&h, "2", "bob@example.com");
    strike(&h, "2", "bob@example.com", "", "invalid_grant", Some(fp));
    let out = export_bob(&h, None);
    import(&h, &out, true);
    let err = h.stderr();
    assert!(err.contains("Overwrote bob@example.com (slot 2)"));
    assert!(err.contains("cleared this slot's stored dead-token strike"));
    assert!(err.contains("same credential generation"));
}

#[test]
fn force_overwrite_with_a_newer_generation_omits_the_generation_note() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    let fp = stored_fp(&h, "2", "bob@example.com");
    strike(&h, "2", "bob@example.com", "", "invalid_grant", Some(fp));
    let out = export_bob(&h, None);
    let mut env = read_json(&out);
    env["accounts"][0]["credentials"]["refreshToken"] = "rtok-2-rotated".into();
    write_json(&out, &env);
    import(&h, &out, true);
    let err = h.stderr();
    assert!(err.contains("cleared this slot's stored dead-token strike"));
    assert!(!err.contains("same credential generation"));
}

#[test]
fn force_overwrite_narrates_only_the_struck_account() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    seed(&h, 3, "carol@example.com");
    strike(&h, "2", "bob@example.com", "", "invalid_grant", None);
    let out = path_of(&h, "both.cswap");
    export(&h, &out);
    import(&h, &out, true);
    let err = h.stderr();
    assert!(err.contains("Overwrote bob@example.com (slot 2)"));
    assert!(err.contains("Overwrote carol@example.com (slot 3)"));
    assert_eq!(
        err.matches("cleared this slot's stored dead-token strike")
            .count(),
        1
    );
}

#[test]
fn force_overwrite_narrates_a_condemned_generation_without_a_refresh_token() {
    let h = linux();
    seed_with(
        &h,
        2,
        "bob@example.com",
        Seed {
            creds: Some(json!({"accessToken": "tok-1", "expiresAt": 9999})),
            ..Default::default()
        },
    );
    let fp = stored_fp(&h, "2", "bob@example.com");
    assert!(fp.starts_with("sha256-full:"), "{fp}");
    strike(&h, "2", "bob@example.com", "", "no_refresh_token", Some(fp));
    let out = export_bob(&h, None);
    import(&h, &out, true);
    let err = h.stderr();
    assert!(err.contains("cleared this slot's stored dead-token strike"));
    assert!(err.contains("same credential generation"));
    assert!(!err.contains("invalid_grant"));
    assert!(!err.contains("refresh-token generation"));
}

// -- import-usage -------------------------------------------------------------

/// A backup whose token is valid (far-future expiry), so it goes straight to
/// the usage request. Distinct per account: two slots holding one credential
/// read as a duplicate login.
fn live_creds(tag: &str) -> Value {
    json!({"claudeAiOauth": {
        "accessToken": format!("tok-{tag}"), "refreshToken": format!("rtok-{tag}"),
        "expiresAt": 4_102_444_800_000_i64}})
}

/// An account row as another machine's `cswap list --json` prints it. Slot 9
/// on purpose: rows are matched by identity, never by slot number.
fn usage_row(h: &Harness, email: &str, org_uuid: &str, pct: Value, age_s: f64) -> Value {
    let usage = json!({"five_hour": {"pct": pct, "resets_at": "2099-01-01T00:00:00+00:00"}});
    let now = h.env.clock.now();
    Value::Object(account_row(
        &AccountRow {
            number: 9,
            email,
            org_uuid,
            usage_entry: Some(Decision::Usage(&usage)),
            usage_fetched_at: Some(epoch_secs(now) - age_s),
            usage_age_s: Some(age_s),
            ..Default::default()
        },
        now,
    ))
}

fn usage_document(rows: Vec<Value>) -> String {
    pyjson::dumps(&json!({"schemaVersion": 1, "activeAccountNumber": null, "accounts": rows}))
}

fn try_import_usage(h: &Harness, document: &str, hold_s: Option<f64>) -> Result<()> {
    let path = path_of(h, "usage.json");
    std::fs::write(&path, document).unwrap();
    import_usage(&h.sw, path.to_str().unwrap(), &mut std::io::empty(), hold_s)
}

fn seed_live(h: &Harness, num: i64, email: &str, tag: &str) {
    seed_with(
        h,
        num,
        email,
        Seed {
            creds: Some(live_creds(tag)),
            ..Default::default()
        },
    );
}

/// Record every usage request's email; answer each with a reading.
fn record_fetches(h: &Harness) -> Arc<Mutex<Vec<String>>> {
    let fetched = Arc::new(Mutex::new(Vec::new()));
    let seen = fetched.clone();
    h.on_profile(|_| None);
    h.on_usage(move |_, call| {
        seen.lock().unwrap().push(call.email.to_owned());
        UsageOutcome {
            usage: Some(json!({"five_hour": {"pct": 1.0}})),
            ..Default::default()
        }
    });
    fetched
}

#[test]
fn rows_are_matched_by_identity() {
    let h = linux();
    seed_org(&h, 1, "alice@example.com", "org-a", "");
    seed(&h, 2, "bob@example.com");
    let unavailable = json!({"email": "alice@example.com", "organizationUuid": "org-a",
        "usageStatus": "unavailable", "usage": null});
    let doc = usage_document(vec![
        usage_row(&h, "bob@example.com", "", json!(42.0), 30.0),
        usage_row(&h, "stranger@example.com", "", json!(42.0), 30.0),
        unavailable,
    ]);
    try_import_usage(&h, &doc, None).unwrap();

    let bob = entry(&h, "2", "bob@example.com", "");
    assert_eq!(bob.last_good.as_ref().unwrap()["five_hour"]["pct"], 42.0);
    assert!((bob.age_s.unwrap() - 30.0).abs() <= 5.0);
    assert!(
        entry(&h, "1", "alice@example.com", "org-a")
            .last_good
            .is_none()
    );
    let err = h.stderr();
    assert!(err.contains("Adopted usage for bob@example.com → slot 2"));
    assert!(err.contains("Done: 1 adopted, 0 kept, 2 skipped"));
}

#[test]
fn a_window_without_a_figure_is_adopted() {
    let h = linux();
    seed(&h, 2, "bob@example.com");
    let doc = usage_document(vec![usage_row(
        &h,
        "bob@example.com",
        "",
        Value::Null,
        30.0,
    )]);
    try_import_usage(&h, &doc, None).unwrap();
    let e = entry(&h, "2", "bob@example.com", "");
    let window = &e.last_good.as_ref().unwrap()["five_hour"];
    assert!(window["pct"].is_null());
    assert_eq!(window["resets_at"], "2099-01-01T00:00:00+00:00");
    assert!(
        h.stderr()
            .contains("Adopted usage for bob@example.com → slot 2")
    );
}

#[test]
fn a_held_account_is_not_fetched() {
    let h = linux();
    seed_live(&h, 1, "alice@example.com", "alice");
    seed_live(&h, 2, "bob@example.com", "bob");
    let doc = usage_document(vec![usage_row(
        &h,
        "bob@example.com",
        "",
        json!(42.0),
        400.0,
    )]);
    try_import_usage(&h, &doc, Some(600.0)).unwrap();
    let fetched = record_fetches(&h);

    let payload = h.sw.list_accounts(false, true, None).unwrap().unwrap();

    assert_eq!(*fetched.lock().unwrap(), ["alice@example.com"], "{payload}");
    let bob = payload["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["email"] == "bob@example.com")
        .unwrap();
    // 400 s is past the stale bound: the hold keeps it decision-grade.
    assert_eq!(bob["usageStatus"], "ok");
    assert_eq!(bob["usage"]["fiveHour"]["pct"], 42.0);
}

#[test]
fn a_zero_hold_hands_the_account_back() {
    let h = linux();
    seed_live(&h, 1, "alice@example.com", "alice");
    let doc = usage_document(vec![usage_row(
        &h,
        "alice@example.com",
        "",
        json!(42.0),
        400.0,
    )]);
    try_import_usage(&h, &doc, Some(600.0)).unwrap();
    assert!(h.stderr().contains("fetching held for up to 600s"));
    try_import_usage(&h, &doc, Some(0.0)).unwrap();
    assert!(h.stderr().contains("holds lifted"));
    let fetched = record_fetches(&h);

    h.sw.list_accounts(false, true, None).unwrap();

    assert_eq!(fetched.lock().unwrap().len(), 1);
}

#[test]
fn a_held_active_account_shows_its_reading_not_token_expired() {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    write_json(
        &h.home.join(".claude.json"),
        &json!({"oauthAccount": {"emailAddress": "alice@example.com", "accountUuid": "acct-1"}}),
    );
    write_json(
        &h.home.join(".claude").join(".credentials.json"),
        &json!({"claudeAiOauth": {"accessToken": "tok", "refreshToken": "rtok", "expiresAt": 1000}}),
    );
    let doc = usage_document(vec![usage_row(
        &h,
        "alice@example.com",
        "",
        json!(42.0),
        30.0,
    )]);
    try_import_usage(&h, &doc, Some(600.0)).unwrap();
    let fetched = record_fetches(&h);

    let payload = h.sw.list_accounts(false, true, None).unwrap().unwrap();

    assert!(fetched.lock().unwrap().is_empty());
    let rows = payload["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["active"], true);
    assert_eq!(rows[0]["usageStatus"], "ok");
    assert_eq!(rows[0]["usage"]["fiveHour"]["pct"], 42.0);
}

#[test]
fn import_usage_reads_stdin() {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    let doc = usage_document(vec![usage_row(
        &h,
        "alice@example.com",
        "",
        json!(42.0),
        30.0,
    )]);
    import_usage(&h.sw, "-", &mut doc.as_bytes(), None).unwrap();
    assert!(entry(&h, "1", "alice@example.com", "").last_good.is_some());
}

#[test]
fn malformed_usage_document_is_refused() {
    for (document, message) in [
        (
            r#"{"schemaVersion": 2, "accounts": []}"#,
            "unsupported usage document schemaVersion",
        ),
        (r#"{"schemaVersion": 1}"#, "no accounts list"),
        ("[]", "must be a JSON object"),
    ] {
        let h = linux();
        let msg = transfer_msg(try_import_usage(&h, document, None));
        assert!(msg.contains(message), "{document}: {msg}");
    }
}

#[test]
fn a_bad_usage_row_writes_nothing() {
    let h = linux();
    seed(&h, 1, "alice@example.com");
    seed(&h, 2, "bob@example.com");
    let mut bad = usage_row(&h, "bob@example.com", "", json!(42.0), 30.0);
    bad["usageAgeSeconds"] = (-5).into();
    let doc = usage_document(vec![
        usage_row(&h, "alice@example.com", "", json!(42.0), 30.0),
        bad,
    ]);
    let msg = transfer_msg(try_import_usage(&h, &doc, None));
    assert!(msg.contains("usageAgeSeconds for bob@example.com"));
    assert!(!h.sw.usage_store().path().exists());
}

#[test]
fn import_usage_missing_file_is_refused() {
    let h = linux();
    let r = import_usage(
        &h.sw,
        path_of(&h, "nope.json").to_str().unwrap(),
        &mut std::io::empty(),
        None,
    );
    assert!(transfer_msg(r).contains("usage file not found"));
}
