//! Ports the `test_switcher.py` classes for this slice's range: email
//! validation, the composite-key lookup, JSON I/O, the live identity, account
//! existence, identifier and alias resolution, the alias commands, directory
//! setup, the next slot number, the salvage copy, the poll-policy inputs, the
//! session-shell guard and the live-session guard.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::Error;
use crate::settings::{set_setting, settings_path};
use crate::switcher::Switcher;
use crate::switcher::testkit::*;

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

// -- TestEmailValidation ---------------------------------------------------

#[test]
fn valid_emails() {
    let h = Harness::new();
    for email in [
        "user@example.com",
        "user.name@example.co.uk",
        "user+tag@example.org",
        "user123@test.io",
    ] {
        assert!(h.sw.validate_email(email), "{email}");
    }
}

#[test]
fn invalid_emails() {
    let h = Harness::new();
    for email in [
        "not-an-email",
        "@example.com",
        "user@",
        "user@.com",
        "",
        "user@com",
    ] {
        assert!(!h.sw.validate_email(email), "{email}");
    }
}

// -- TestFindAccountSlot ---------------------------------------------------

fn slot_data() -> Map<String, Value> {
    obj(json!({"accounts": {
        "1": {"email": "user@example.com", "organizationUuid": ""},
        "2": {"email": "user@example.com", "organizationUuid": "org-123"},
        "3": {"email": "other@example.com"},
    }}))
}

#[test]
fn find_account_slot_matches_composite_identity() {
    let d = slot_data();
    assert_eq!(
        Switcher::find_account_slot(&d, "user@example.com", "org-123").as_deref(),
        Some("2")
    );
    assert_eq!(
        Switcher::find_account_slot(&d, "user@example.com", "org-999"),
        None
    );
    assert_eq!(
        Switcher::find_account_slot(&d, "nobody@example.com", ""),
        None
    );
}

#[test]
fn find_account_slot_empty_org_matches_missing_or_empty_field() {
    let d = slot_data();
    assert_eq!(
        Switcher::find_account_slot(&d, "user@example.com", "").as_deref(),
        Some("1")
    );
    assert_eq!(
        Switcher::find_account_slot(&d, "other@example.com", "").as_deref(),
        Some("3")
    );
    assert_eq!(
        Switcher::find_account_slot(&Map::new(), "user@example.com", ""),
        None
    );
}

// -- TestJsonOperations ----------------------------------------------------

#[test]
fn write_and_read_json() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let path = h.sw.backup_dir.join("test.json");
    let data = obj(json!({"key": "value", "number": 42, "nested": {"a": 1}}));
    h.sw.write_json(&path, &data).unwrap();
    assert_eq!(h.sw.read_json(&path), Some(data));
}

#[test]
fn read_nonexistent_json_is_none() {
    let h = Harness::new();
    assert_eq!(h.sw.read_json(Path::new("/nonexistent/path.json")), None);
    assert!(
        h.sw.read_json_strict(Path::new("/nonexistent/path.json"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn read_invalid_json_is_none_and_strict_refuses() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let path = h.sw.backup_dir.join("invalid.json");
    std::fs::write(&path, "not valid json {{{").unwrap();
    assert_eq!(h.sw.read_json(&path), None);
    let err = h.sw.read_json_strict(&path).unwrap_err();
    assert!(matches!(&err, Error::Config(m) if m.contains("could not be parsed")));
}

#[test]
fn read_json_refuses_a_non_object_payload() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let path = h.sw.backup_dir.join("list.json");
    std::fs::write(&path, "[1, 2]").unwrap();
    assert_eq!(h.sw.read_json(&path), None);
    let err = h.sw.read_json_strict(&path).unwrap_err();
    assert!(matches!(&err, Error::Config(m) if m.contains("holds list, not a JSON object")));
}

#[test]
fn torn_sequence_file_is_an_error_not_an_empty_roster() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    h.hand_edit("{\"accounts\": {\"1\":");
    assert!(matches!(h.sw.get_sequence_data(), Err(Error::Config(_))));
    assert!(
        h.sw.resolve_account_identifier("account1@example.com")
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn json_file_permissions_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let path = h.sw.backup_dir.join("secure.json");
    h.sw.write_json(&path, &obj(json!({"secret": "data"})))
        .unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[cfg(unix)]
#[test]
fn write_json_keeps_a_symlinked_config() {
    let h = Harness::new();
    let dotfiles = h.home.join("dotfiles");
    std::fs::create_dir_all(&dotfiles).unwrap();
    let tracked = dotfiles.join("claude.json");
    std::fs::write(&tracked, "{}").unwrap();
    let link = h.home.join(".claude.json");
    std::os::unix::fs::symlink(&tracked, &link).unwrap();
    h.sw.write_json(
        &link,
        &obj(json!({"oauthAccount": {"emailAddress": "a@example.com"}})),
    )
    .unwrap();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&tracked).unwrap()).unwrap();
    assert_eq!(written["oauthAccount"]["emailAddress"], "a@example.com");
}

#[test]
fn write_json_writes_python_indent2_text() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    let text = String::from_utf8(h.sequence_bytes()).unwrap();
    assert!(text.starts_with("{\n  \"activeAccountNumber\": 1,\n"));
}

// -- TestGetCurrentAccount -------------------------------------------------

#[test]
fn current_account_without_config_is_none() {
    let h = Harness::new();
    assert_eq!(h.sw.get_current_account(), None);
    assert!(!h.sw.has_live_login());
}

#[test]
fn current_account_from_valid_config() {
    let h = Harness::new();
    h.mock_claude_config();
    assert_eq!(
        h.sw.get_current_account(),
        Some(("test@example.com".into(), String::new()))
    );
    assert_eq!(
        h.sw.get_current_identity_triple(),
        Some((
            "test@example.com".into(),
            String::new(),
            "test-uuid-1234".into()
        ))
    );
}

#[test]
fn current_account_without_oauth_or_with_empty_email_is_none() {
    let h = Harness::new();
    std::fs::write(h.home.join(".claude.json"), r#"{"other": "data"}"#).unwrap();
    assert_eq!(h.sw.get_current_account(), None);
    std::fs::write(
        h.home.join(".claude.json"),
        r#"{"oauthAccount": {"emailAddress": "", "accountUuid": "uuid"}}"#,
    )
    .unwrap();
    assert_eq!(h.sw.get_current_account(), None);
}

#[test]
fn current_account_number_never_guesses() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    assert_eq!(h.sw.current_account_number().unwrap(), None);
    h.mock_claude_config(); // test@example.com: not managed
    assert_eq!(h.sw.current_account_number().unwrap(), None);
    assert!(h.sw.has_live_login());
    h.make_live("account2@example.com", 2);
    assert_eq!(h.sw.current_account_number().unwrap().as_deref(), Some("2"));
}

#[test]
fn config_with_unicode_punctuation_is_readable() {
    let h = Harness::new();
    std::fs::write(
        h.home.join(".claude.json"),
        "{\"oauthAccount\": {\"emailAddress\": \"user@example.com\", \"displayName\": \
         \"Name with \u{201c}smart\u{201d} quotes\"}}",
    )
    .unwrap();
    assert_eq!(h.sw.claude_config_path(), h.home.join(".claude.json"));
    assert_eq!(
        h.sw.get_current_account(),
        Some(("user@example.com".into(), String::new()))
    );
}

// -- TestAccountExists / TestGetNextAccountNumber ---------------------------

#[test]
fn account_exists_by_composite_key() {
    let h = Harness::new();
    assert!(!h.sw.account_exists("any@example.com", "").unwrap());
    h.write_sequence(&sample_sequence_data());
    assert!(h.sw.account_exists("account1@example.com", "").unwrap());
    assert!(!h.sw.account_exists("nonexistent@example.com", "").unwrap());
}

#[test]
fn next_account_number() {
    let h = Harness::new();
    assert_eq!(h.sw.get_next_account_number().unwrap(), 1);
    h.write_sequence(&sample_sequence_data());
    assert_eq!(h.sw.get_next_account_number().unwrap(), 3);
}

// -- TestResolveAccountIdentifier / TestResolveByAlias ----------------------

#[test]
fn resolve_by_number_and_email() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    let r = |id: &str| h.sw.resolve_account_identifier(id).unwrap();
    assert_eq!(r("1").as_deref(), Some("1"));
    assert_eq!(r("2").as_deref(), Some("2"));
    assert_eq!(r("account1@example.com").as_deref(), Some("1"));
    assert_eq!(r("account2@example.com").as_deref(), Some("2"));
    assert_eq!(r("nonexistent@example.com"), None);
    assert_eq!(r("999").as_deref(), Some("999")); // numbers pass through
}

#[test]
fn empty_identifier_never_matches_an_aliasless_account() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    assert_eq!(h.sw.find_account_by_alias("").unwrap(), None);
    assert_eq!(h.sw.resolve_account_identifier("").unwrap(), None);
}

#[test]
fn resolve_by_alias_case_insensitive_with_precedence() {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["2"]["alias"] = json!("dev");
    h.write_sequence(&data);
    let r = |id: &str| h.sw.resolve_account_identifier(id).unwrap();
    assert_eq!(r("dev").as_deref(), Some("2"));
    assert_eq!(r("DEV").as_deref(), Some("2"));
    assert_eq!(r("1").as_deref(), Some("1"));
    assert_eq!(r("account1@example.com").as_deref(), Some("1"));
}

#[test]
fn resolve_account_public_wrapper_supports_alias() {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["2"]["alias"] = json!("dev");
    h.write_sequence(&data);
    let (num, email, _org) = h.sw.resolve_account("dev").unwrap();
    assert_eq!(
        (num.as_str(), email.as_str()),
        ("2", "account2@example.com")
    );
}

#[test]
fn ambiguous_email_is_a_config_error_naming_the_slots() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data_with_org());
    let err = h.sw.resolve_account("user@example.com").unwrap_err();
    assert!(
        matches!(&err, Error::Config(m) if m.contains("1 [Acme Corp], 2 [personal]")),
        "{err}"
    );
}

#[test]
fn resolve_account_unknown_is_account_not_found() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    assert!(matches!(
        h.sw.resolve_account("nosuch@example.com"),
        Err(Error::AccountNotFound(_))
    ));
    assert!(matches!(
        h.sw.resolve_account("9"),
        Err(Error::AccountNotFound(m)) if m == "Account-9 does not exist"
    ));
}

#[test]
fn org_fields_are_backfilled_from_live_config_and_backups() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data_pre_v06());
    h.mock_org_claude_config(); // user@example.com is live, in Acme Corp
    h.sw.write_account_config(
        "2",
        "other@example.com",
        r#"{"oauthAccount": {"organizationUuid": "org-2", "organizationName": "Two"}}"#,
    )
    .unwrap();
    let data = h.sw.get_sequence_data_migrated().unwrap().unwrap();
    assert_eq!(data["accounts"]["1"]["organizationUuid"], "org-uuid-5678");
    assert_eq!(data["accounts"]["1"]["organizationName"], "Acme Corp");
    assert_eq!(data["accounts"]["2"]["organizationUuid"], "org-2");
    assert_eq!(h.record("2")["organizationName"], "Two");
}

// -- TestAliasCommand ------------------------------------------------------

#[test]
fn set_alias_by_number_email_and_normalizes() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    assert_eq!(
        h.sw.set_alias("2", "DEV").unwrap(),
        ("2".into(), "dev".into())
    );
    assert_eq!(h.record("2")["alias"], "dev");
    let (num, _) = h.sw.set_alias("account1@example.com", "one").unwrap();
    assert_eq!(num, "1");
}

#[test]
fn rename_via_existing_alias_identifier() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    h.sw.set_alias("1", "dev").unwrap();
    assert_eq!(
        h.sw.set_alias("dev", "prod").unwrap(),
        ("1".into(), "prod".into())
    );
    assert_eq!(
        h.sw.resolve_account_identifier("prod").unwrap().as_deref(),
        Some("1")
    );
    assert_eq!(h.sw.resolve_account_identifier("dev").unwrap(), None);
}

#[test]
fn set_alias_refusals() {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["1"]["alias"] = json!("dev");
    h.write_sequence(&data);
    assert!(matches!(
        h.sw.set_alias("2", "123"),
        Err(Error::Validation(_))
    ));
    assert!(matches!(h.sw.set_alias("2", "dev"), Err(Error::Config(_))));
    assert!(matches!(
        h.sw.set_alias("999", "x"),
        Err(Error::AccountNotFound(_))
    ));
}

#[test]
fn unset_alias_and_idempotence() {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["2"]["alias"] = json!("dev");
    h.write_sequence(&data);
    assert_eq!(h.sw.unset_alias("2").unwrap(), "2");
    assert!(!h.record("2").contains_key("alias"));
    let before = h.sequence_bytes();
    h.sw.unset_alias("2").unwrap();
    h.sw.unset_alias("2").unwrap();
    assert_eq!(h.sequence_bytes(), before, "a no-op unset writes nothing");
}

#[test]
fn list_aliases_in_slot_order() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    assert!(h.sw.list_aliases().unwrap().is_empty());
    h.sw.set_alias("2", "content").unwrap();
    h.sw.set_alias("1", "dev").unwrap();
    assert_eq!(
        h.sw.list_aliases().unwrap(),
        vec![
            ("1".into(), "dev".into(), "account1@example.com".into()),
            ("2".into(), "content".into(), "account2@example.com".into()),
        ]
    );
}

// -- TestDirectorySetup ----------------------------------------------------

#[test]
fn setup_creates_private_directories() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    for dir in [&h.sw.backup_dir, &h.sw.configs_dir, &h.sw.credentials_dir] {
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }
}

// -- TestSalvageCopyMode ---------------------------------------------------

#[test]
fn salvage_copy_keeps_the_bytes_privately_and_never_collides() {
    let h = Harness::new();
    let config = h.home.join(".claude.json");
    std::fs::write(&config, r#"{"primaryApiKey": "sk-test", "torn":"#).unwrap();
    let mut warnings = Vec::new();
    let first =
        h.sw.salvage_unreadable(&config, true, &mut warnings)
            .unwrap();
    let second =
        h.sw.salvage_unreadable(&config, false, &mut warnings)
            .unwrap();
    assert_ne!(first, second);
    assert_eq!(
        std::fs::read(&first).unwrap(),
        std::fs::read(&config).unwrap()
    );
    let first_name = first.file_name().unwrap().to_string_lossy().into_owned();
    assert!(first_name.starts_with(".claude.json.unreadable-"));
    assert!(!first_name.contains(':'));
    assert!(second.to_string_lossy().ends_with(".1"));
    assert_eq!(warnings.len(), 2);
    assert!(
        h.stdout()
            .contains("could not be parsed — a copy was kept at")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&first).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let leftovers: Vec<_> = std::fs::read_dir(&h.home)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
}

// -- TestPollPolicyInputsCarryTheWeeklyLine --------------------------------

#[test]
fn poll_inputs_come_from_the_file_then_the_pin_then_the_file_again() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let root = h.sw.backup_dir.clone();
    set_setting(&h.env, &root, "autoswitch.threshold", "85").unwrap();
    set_setting(&h.env, &root, "autoswitch.weeklyThreshold", "97").unwrap();
    set_setting(&h.env, &root, "autoswitch.model", "Fable").unwrap();
    let inputs = |t: f64, w: Option<f64>, m: &[&str]| crate::switcher::PollInputs {
        threshold: t,
        weekly_threshold: w,
        models: m.iter().map(|s| s.to_string()).collect(),
    };
    assert_eq!(
        h.sw.poll_policy_inputs(),
        inputs(85.0, Some(97.0), &["Fable"])
    );

    // A later edit is picked up through the mtime key (bumped explicitly so a
    // same-second rewrite cannot hide behind filesystem granularity).
    set_setting(&h.env, &root, "autoswitch.weeklyThreshold", "99").unwrap();
    let path = settings_path(&root);
    let later =
        std::fs::metadata(&path).unwrap().modified().unwrap() + std::time::Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(later)
        .unwrap();
    assert_eq!(
        h.sw.poll_policy_inputs(),
        inputs(85.0, Some(99.0), &["Fable"])
    );

    h.sw.set_poll_policy_inputs(80.0, None, Vec::new());
    assert_eq!(h.sw.poll_policy_inputs(), inputs(80.0, None, &[]));
    h.sw.clear_poll_policy_inputs();
    assert_eq!(
        h.sw.poll_policy_inputs(),
        inputs(85.0, Some(99.0), &["Fable"])
    );
}

#[test]
fn probe_options_follow_the_usage_settings() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let off = h.sw.probe_options(None);
    assert!(!off.header_probe && !off.scoped_probe && !off.request_log);
    set_setting(&h.env, &h.sw.backup_dir, "usage.headerProbe", "true").unwrap();
    let last = json!({"five_hour": {"pct": 1.0}});
    let on = h.sw.probe_options(Some(&last));
    assert!(on.header_probe);
    assert_eq!(on.last_usage, Some(&last));
}

// -- _refuse_session_shell -------------------------------------------------

#[test]
fn mutations_are_refused_inside_a_session_shell() {
    let h = Harness::with_env(crate::Platform::Linux, |env| {
        let root = crate::paths::backup_root(&env);
        let profile = crate::session::session_dir_for(&root, "1", "account1@example.com");
        env.with_var("CLAUDE_CONFIG_DIR", profile.as_os_str())
    });
    h.write_sequence(&sample_sequence_data());
    for result in [
        h.sw.set_alias("1", "dev").map(|_| ()),
        h.sw.unset_alias("1").map(|_| ()),
        h.sw.swap_accounts("1", "2").map(|_| ()),
        h.sw.move_account("1", "5").map(|_| ()),
    ] {
        assert!(
            matches!(&result, Err(Error::Switch(m)) if m.contains("session profile")),
            "{result:?}"
        );
    }
}

#[test]
fn a_config_dir_outside_the_sessions_tree_is_not_a_session_shell() {
    let h = Harness::with_env(crate::Platform::Linux, |env| {
        let other = env.home.join("elsewhere");
        env.with_var("CLAUDE_CONFIG_DIR", other.as_os_str())
    });
    h.write_sequence(&sample_sequence_data());
    h.sw.set_alias("1", "dev").unwrap();
}

// -- TestLiveSessionGuardOnAnUnreadableRecord ------------------------------

#[test]
fn unreadable_session_record_refuses_like_a_live_one() {
    let h = Harness::new();
    let d = h.sw.session_dir("2", "test@example.com").join("sessions");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("9999.json"), "not json{{{").unwrap();
    let err =
        h.sw.ensure_no_live_session("2", "test@example.com", "the operation")
            .unwrap_err();
    assert!(matches!(&err, Error::Session(m) if m.contains("could not be read")));
}

#[test]
fn readable_and_empty_sessions_still_permit() {
    let h = Harness::new();
    std::fs::create_dir_all(h.sw.session_dir("2", "test@example.com").join("sessions")).unwrap();
    h.sw.ensure_no_live_session("2", "test@example.com", "the operation")
        .unwrap();
}

#[test]
fn a_live_session_refuses_with_its_pid() {
    let h = Harness::new();
    let d = h.sw.session_dir("2", "test@example.com").join("sessions");
    std::fs::create_dir_all(&d).unwrap();
    let pid = std::process::id();
    std::fs::write(d.join(format!("{pid}.json")), format!("{{\"pid\": {pid}}}")).unwrap();
    assert_eq!(
        h.sw.live_session_pids_for("2", "test@example.com"),
        vec![i64::from(pid)]
    );
    let err =
        h.sw.ensure_no_live_session("2", "test@example.com", "the operation")
            .unwrap_err();
    assert!(matches!(&err, Error::Session(m) if m.contains(&format!("PID {pid}"))));
}

// -- accessors -------------------------------------------------------------

#[test]
fn account_identity_kind_email_and_uuid_backfill() {
    let h = Harness::new();
    let mut data = sample_sequence_data();
    data["accounts"]["2"]["uuid"] = json!("");
    data["accounts"]["2"]["kind"] = json!("api_key");
    h.write_sequence(&data);
    assert_eq!(h.sw.account_kind_for("1").unwrap(), "oauth");
    assert_eq!(h.sw.account_kind_for("2").unwrap(), "api_key");
    assert_eq!(h.sw.account_kind(None).unwrap(), "oauth");
    assert_eq!(h.sw.account_email("2").unwrap(), "account2@example.com");
    assert_eq!(h.sw.account_email("9").unwrap(), "");
    let identity = h.sw.account_identity("1").unwrap();
    assert_eq!(identity["uuid"], "uuid-1");
    assert_eq!(identity["organizationUuid"], "");

    // Fills only an empty uuid, and only for the expected identity.
    h.sw.backfill_account_uuid("2", "u-new", Some("someone@else"), None)
        .unwrap();
    assert_eq!(h.record("2")["uuid"], "");
    h.sw.backfill_account_uuid("2", "u-new", Some("account2@example.com"), Some(""))
        .unwrap();
    assert_eq!(h.record("2")["uuid"], "u-new");
    h.sw.backfill_account_uuid("1", "u-other", None, None)
        .unwrap();
    assert_eq!(h.record("1")["uuid"], "uuid-1");
}

#[test]
fn switcher_new_migrates_a_legacy_backup_dir_on_linux() {
    let h = Harness::new();
    let legacy = crate::paths::legacy_backup_root(&h.env);
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("sequence.json"), "{}").unwrap();
    let (console, _out, err) = super::super::Console::captured(Default::default());
    let sw = Switcher::new(h.env.clone(), console, false).unwrap();
    assert!(sw.sequence_file.exists());
    assert!(err.take().contains("claude-swap: migrated data from"));
}

// -- directory mappings ----------------------------------------------------

#[test]
fn slot_for_directory_and_list_mappings() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    let store = crate::mappings::MappingStore::new(h.env.clone(), &h.sw.backup_dir);
    let proj = h.home.join("proj");
    let gone = h.home.join("gone");
    std::fs::create_dir_all(proj.join("sub")).unwrap();
    std::fs::create_dir_all(&gone).unwrap();
    assert_eq!(h.sw.slot_for_directory(&proj).unwrap(), (None, None));
    h.sw.list_mappings().unwrap();
    assert!(h.stdout().contains("No directory mappings yet."));

    store.set(&proj, "account2@example.com", "").unwrap();
    store.set(&gone, "removed@example.com", "").unwrap();
    assert_eq!(
        h.sw.slot_for_directory(&proj.join("sub")).unwrap(),
        (Some("2".into()), Some("account2@example.com".into()))
    );
    assert_eq!(
        h.sw.slot_for_directory(&gone).unwrap(),
        (None, Some("removed@example.com".into()))
    );
    h.sw.list_mappings().unwrap();
    let out = h.stdout();
    assert!(out.starts_with("Directory mappings:\n"));
    assert!(out.contains("→ 2: account2@example.com\n"), "{out}");
    assert!(out.contains("→ removed@example.com (account removed)"));
}

// -- usage glue ------------------------------------------------------------

#[test]
fn usage_fetch_stamps_read_the_store_without_fetching() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    let stamps = h.sw.usage_fetch_stamps().unwrap();
    assert_eq!(stamps.len(), 2);
    assert!(stamps.values().all(Option::is_none));
}

#[test]
fn later_slice_methods_say_so() {
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    for err in [
        h.sw.build_accounts_info().unwrap_err(),
        h.sw.usage_entries_by_account(None, false).unwrap_err(),
        h.sw.accounts_snapshot(None).unwrap_err(),
        h.sw.usage_by_account().unwrap_err(),
        h.sw.refresh_subscription_plans().unwrap_err(),
    ] {
        assert!(
            matches!(&err, Error::Switch(m) if m.starts_with("not yet ported: _")),
            "{err}"
        );
    }
}

#[test]
fn stored_plans_need_a_valid_record() {
    let h = Harness::new();
    h.sw.setup_directories().unwrap();
    let rows = vec![
        crate::switcher::AccountInfoRow {
            number: 1,
            email: "a@x.io".into(),
            ..Default::default()
        },
        crate::switcher::AccountInfoRow {
            number: 2,
            email: "b@x.io".into(),
            ..Default::default()
        },
    ];
    let mut updates = Map::new();
    updates.insert(
        crate::subscription::identity_key("a@x.io", Some("")),
        json!({"plan": {"tier": "default_claude_max_20x"}, "fetchedAt": 1.0}),
    );
    updates.insert(
        crate::subscription::identity_key("b@x.io", Some("")),
        json!({"retryAt": 9e18, "attemptedAt": 1.0}),
    );
    h.sw.subscription_store().save(&updates).unwrap();
    let plans = h.sw.stored_subscription_plans(&rows);
    assert_eq!(plans.keys().collect::<Vec<_>>(), ["1"]);
    // An empty fetch set never touches the network, for plans too.
    let none = std::collections::BTreeSet::new();
    assert_eq!(h.sw.plans_for_pass(&rows, Some(&none)).unwrap(), plans);
}

#[test]
fn plan_collection_skips_slots_without_a_usable_token() {
    // No credential anywhere: nothing is due-and-fetchable, so no request is
    // made and nothing is written.
    let h = Harness::new();
    h.write_sequence(&sample_sequence_data());
    let rows = vec![crate::switcher::AccountInfoRow {
        number: 1,
        email: "account1@example.com".into(),
        ..Default::default()
    }];
    assert!(h.sw.collect_subscription_plans(&rows).unwrap().is_empty());
    assert!(!h.sw.subscription_store().path().exists());
}
