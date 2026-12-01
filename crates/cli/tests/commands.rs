//! Command behaviour tests, ported from the behavioural parts of
//! `tests/test_cli.py`, `tests/test_config_cli.py` and
//! `tests/test_account_policy_cli.py`: argv in, run against a sandboxed `Env`
//! and a captured console, exit code and output out. Never the real home or
//! Keychain.

use std::path::{Path, PathBuf};

use cswap::{Context, execute};
use cswap_core::printer::Printer;
use cswap_core::switcher::{Console, Switcher};
use cswap_core::{Env, Platform, pyjson, update_check};
use serde_json::{Map, Value, json};

struct Home {
    _tmp: tempfile::TempDir,
    env: Env,
}

struct Out {
    code: u8,
    out: String,
    err: String,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        Home { _tmp: tmp, env }
    }

    fn home(&self) -> &Path {
        &self.env.home
    }

    fn backup_root(&self) -> PathBuf {
        cswap_core::paths::backup_root(&self.env)
    }

    fn switcher(&self) -> Switcher {
        let (console, _, _) = Console::captured(Printer::default());
        Switcher::new(self.env.clone(), console, false).unwrap()
    }

    fn run_with(&self, args: &[&str], tweak: impl FnOnce(&mut Context)) -> Out {
        let (console, out, err) = Console::captured(Printer::default());
        let mut ctx = Context::new(self.env.clone(), console, "cswap");
        ctx.update_notice = |_, _, _, _| None;
        tweak(&mut ctx);
        let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let code = execute(&ctx, &argv);
        Out {
            code,
            out: out.take(),
            err: err.take(),
        }
    }

    fn run(&self, args: &[&str]) -> Out {
        self.run_with(args, |_| {})
    }

    /// `PolicyStoreBase._seed`: a slot with credential and config backups
    /// and its roster record; the first seeded slot is active.
    fn seed(&self, num: i64, email: &str) {
        let sw = self.switcher();
        sw.setup_directories().unwrap();
        let n = num.to_string();
        sw.write_account_credentials(
            &n,
            email,
            &pyjson::dumps(&json!({"claudeAiOauth": {
                "accessToken": format!("sk-{num}"), "refreshToken": format!("rt-{num}")}})),
        )
        .unwrap();
        sw.write_account_config(
            &n,
            email,
            &pyjson::dumps(&json!({"oauthAccount": {
                "emailAddress": email, "accountUuid": format!("uuid-{num}")}})),
        )
        .unwrap();
        let mut data = sw.get_sequence_data().unwrap().unwrap_or_else(|| {
            json!({"activeAccountNumber": null, "lastUpdated": "", "sequence": [], "accounts": {}})
                .as_object()
                .unwrap()
                .clone()
        });
        data["accounts"].as_object_mut().unwrap().insert(
            n,
            json!({
                "email": email, "uuid": format!("uuid-{num}"),
                "organizationUuid": "", "organizationName": "",
                "added": "2024-01-01T00:00:00Z",
            }),
        );
        let seq = data["sequence"].as_array_mut().unwrap();
        if !seq.iter().any(|v| v.as_i64() == Some(num)) {
            seq.push(json!(num));
            seq.sort_by_key(|v| v.as_i64().unwrap_or(i64::MAX));
        }
        if data["activeAccountNumber"].is_null() {
            data.insert("activeAccountNumber".into(), json!(num));
        }
        data.insert("lastUpdated".into(), json!("2024-01-01T00:00:00Z"));
        sw.write_json(&sw.sequence_file, &data).unwrap();
    }

    /// `PolicyStoreBase._fleet`: `account-<n>@example.test` in slots 1..=count.
    fn fleet(&self, count: i64) {
        for n in 1..=count {
            self.seed(n, &format!("account-{n}@example.test"));
        }
    }

    fn data(&self) -> Map<String, Value> {
        self.switcher().get_sequence_data().unwrap().unwrap()
    }

    fn record(&self, num: &str) -> Map<String, Value> {
        self.data()["accounts"][num].as_object().unwrap().clone()
    }

    fn edit_record(&self, num: &str, f: impl FnOnce(&mut Map<String, Value>)) {
        let sw = self.switcher();
        let mut data = sw.get_sequence_data().unwrap().unwrap();
        f(data["accounts"][num].as_object_mut().unwrap());
        sw.write_json(&sw.sequence_file, &data).unwrap();
    }

    fn sequence_bytes(&self) -> Vec<u8> {
        std::fs::read(self.backup_root().join("sequence.json")).unwrap()
    }

    fn settings_file(&self) -> PathBuf {
        let out = self.run(&["config", "path"]);
        assert_eq!(out.code, 0);
        PathBuf::from(out.out.trim())
    }
}

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not one JSON value ({e}): {text:?}"))
}

// ---------------------------------------------------------------------------
// main(): errors, JSON, the update hint

#[test]
fn upgrade_is_dispatched_and_never_leaves_the_sandbox() {
    // The sandboxed Env refuses GitHub before a byte is sent; nothing is written.
    let h = Home::new();
    let exe = h.home().join("cswap");
    std::fs::write(&exe, b"old").unwrap();
    for verb in ["upgrade", "update"] {
        let out = h.run_with(&[verb], |ctx| ctx.exe = Some(exe.clone()));
        assert_eq!(out.code, 1, "{verb}");
        assert!(!out.err.contains("not ported"), "{}", out.err);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }
}

static LAUNCHED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn record_launch(
    _env: &cswap_core::Env,
    _exe: Option<&std::path::Path>,
    arg: &str,
) -> std::io::Result<()> {
    LAUNCHED.lock().unwrap().push(arg.to_string());
    Ok(())
}

fn no_app(
    _env: &cswap_core::Env,
    _exe: Option<&std::path::Path>,
    _arg: &str,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "the cswap tray app is not installed",
    ))
}

#[test]
fn dashboard_verbs_open_the_tray_app_on_their_view() {
    let h = Home::new();
    for (args, want) in [
        (&["tui"][..], "--dashboard"),
        (&["watch"], "--watch"),
        (&["menubar"], "--tray"),
    ] {
        let out = h.run_with(args, |c| c.launch_app = record_launch);
        assert_eq!(out.code, 0, "{args:?}: {}", out.err);
        assert!(
            LAUNCHED.lock().unwrap().iter().any(|a| a == want),
            "{args:?}"
        );
    }
}

#[test]
fn service_actions_point_at_the_apps_start_at_login() {
    let h = Home::new();
    let out = h.run_with(&["menubar", "--install-service"], |c| c.launch_app = no_app);
    assert_eq!(out.code, 1);
    assert!(out.err.contains("Start at login"), "{}", out.err);
}

#[test]
fn a_missing_tray_app_is_reported() {
    let h = Home::new();
    let out = h.run_with(&["watch"], |c| c.launch_app = no_app);
    assert_eq!(out.code, 1);
    assert!(
        out.err.contains("could not open the tray app"),
        "{}",
        out.err
    );
    assert!(
        out.err.contains("Install it from the latest release"),
        "{}",
        out.err
    );
}

#[test]
fn bare_cswap_without_the_tray_app_shows_help() {
    let h = Home::new();
    let out = h.run_with(&["tui"], |c| c.launch_app = no_app);
    assert_eq!(out.code, 0);
    assert!(
        out.out.contains("cswap config [set KEY VALUE]"),
        "{}",
        out.out
    );
    assert!(out.err.contains("isn't installed"), "{}", out.err);
}

#[test]
fn a_usage_error_is_exit_2_never_the_envelope() {
    let h = Home::new();
    let out = h.run(&["--purge", "--json"]);
    assert_eq!(out.code, 2);
    assert!(out.out.is_empty());
    assert!(out.err.contains("--json can only be used with"));
}

#[test]
fn help_prints_on_stdout_and_exits_0() {
    let h = Home::new();
    let out = h.run(&["help"]);
    assert_eq!(out.code, 0);
    assert!(out.out.contains("cswap config [set KEY VALUE]"));
    assert!(out.err.is_empty());
}

#[test]
fn status_with_no_account() {
    let h = Home::new();
    let out = h.run(&["status"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert!(out.out.contains("No active Claude account"), "{}", out.out);
}

#[test]
fn status_json_with_no_account_is_one_json_object() {
    let h = Home::new();
    let out = h.run(&["status", "--json"]);
    assert_eq!(out.code, 0);
    let payload = parse_json(&out.out);
    assert_eq!(payload["schemaVersion"], 1);
    assert!(out.err.is_empty());
}

#[test]
fn list_json_with_no_accounts_is_the_empty_payload() {
    let h = Home::new();
    let out = h.run(&["list", "--json"]);
    assert_eq!(out.code, 0, "{}", out.err);
    let payload = parse_json(&out.out);
    assert_eq!(payload["schemaVersion"], 1);
    assert_eq!(payload["accounts"], json!([]));
}

#[test]
fn list_with_no_accounts_runs_the_first_run_setup() {
    let h = Home::new();
    // The prompt reads end of input as "no".
    let out = h.run(&["list"]);
    assert_eq!(out.code, 0, "{}", out.err);
    let text = out.out.to_lowercase();
    assert!(
        text.contains("no accounts") || text.contains("managed"),
        "{}",
        out.out
    );
}

#[test]
fn json_errors_go_to_stdout_as_the_envelope() {
    let h = Home::new();
    // No roster: a switch is a ConfigError.
    let out = h.run(&["switch", "--json"]);
    assert_eq!(out.code, 1);
    assert!(out.err.is_empty());
    let envelope = parse_json(&out.out);
    assert_eq!(
        envelope,
        json!({"schemaVersion": 1, "error": {
            "type": "ConfigError", "message": "No accounts are managed yet"}})
    );
    assert_eq!(out.out, format!("{}\n", pyjson::dumps_indent2(&envelope)));

    let out = h.run(&["switch"]);
    assert_eq!(out.code, 1);
    assert!(out.out.is_empty());
    assert_eq!(out.err, "Error: No accounts are managed yet\n");
}

#[test]
fn switch_to_an_unknown_account_names_the_error_type() {
    let h = Home::new();
    h.fleet(2);
    let out = h.run(&["switch", "9", "--json"]);
    assert_eq!(out.code, 1);
    let envelope = parse_json(&out.out);
    assert_eq!(envelope["schemaVersion"], 1);
    assert!(
        envelope["error"]["type"]
            .as_str()
            .unwrap()
            .ends_with("Error"),
        "{envelope}"
    );
}

#[test]
fn the_update_hint_follows_a_main_command_on_stderr() {
    let h = Home::new();
    let notice: cswap::UpdateNotice = |_, inv, version, _| {
        assert!(!inv.json && !inv.purge && !inv.upgrade);
        assert_eq!(version, cswap::VERSION);
        Some("A newer version of claude-swap is available.".into())
    };
    let out = h.run_with(&["status"], |c| c.update_notice = notice);
    assert_eq!(out.code, 0);
    assert_eq!(out.err, "\nA newer version of claude-swap is available.\n");

    // The verbs with their own parser return before it.
    let out = h.run_with(&["config", "path"], |c| c.update_notice = notice);
    assert!(out.err.is_empty());
    // A failed command exits before it.
    let out = h.run_with(&["switch"], |c| c.update_notice = notice);
    assert!(!out.err.contains("newer version"));
}

#[test]
fn the_update_hint_is_asked_with_the_json_flag() {
    let h = Home::new();
    let notice: cswap::UpdateNotice = |env, inv, version, exe| {
        assert!(inv.json);
        update_check::passive_notice(env, inv, version, exe)
    };
    let out = h.run_with(&["status", "--json"], |c| c.update_notice = notice);
    assert_eq!(out.code, 0);
    assert!(out.err.is_empty());
}

#[test]
fn updates_check_false_skips_the_real_check() {
    let h = Home::new();
    assert_eq!(h.run(&["config", "set", "updates.check", "false"]).code, 0);
    let out = h.run_with(&["status"], |c| {
        c.update_notice = update_check::passive_notice
    });
    assert_eq!(out.code, 0);
    assert!(!update_check::cache_path(&h.env).exists());
}

#[cfg(unix)]
#[test]
fn every_command_refuses_root_outside_a_container() {
    let h = Home::new();
    h.fleet(2);
    let before = h.sequence_bytes();
    for args in [
        &["list"][..],
        &["status", "--json"],
        &["map", "2", "/tmp"],
        &["unmap", "/tmp"],
        &["alias", "2", "dev"],
        &["threshold", "2", "85"],
        &["priority", "2", "3"],
        &["fallback", "2"],
        &["swap", "1", "2"],
        &["move", "1", "3"],
        &["unclaimed"],
        &["config", "path"],
    ] {
        let out = h.run_with(args, |c| c.is_root = true);
        assert_eq!(out.code, 1, "{args:?}");
        assert!(out.out.is_empty(), "{args:?}: {}", out.out);
        assert_eq!(
            out.err,
            "Error: Do not run this script as root (unless running in a container)\n"
        );
    }
    assert_eq!(h.sequence_bytes(), before);

    // Inside a container root is fine.
    let env = h.env.clone().with_var("CONTAINER", "1");
    let (console, out, _) = Console::captured(Printer::default());
    let mut ctx = Context::new(env, console, "cswap");
    ctx.is_root = true;
    ctx.update_notice = |_, _, _, _| None;
    assert_eq!(execute(&ctx, &["config".into(), "path".into()]), 0);
    assert!(out.take().trim().ends_with("settings.json"));
}

#[test]
fn colour_follows_force_color() {
    let h = Home::new();
    h.fleet(1);
    let env = h.env.clone().with_var("FORCE_COLOR", "1");
    let (console, out, _) = Console::captured(Printer::default());
    let mut ctx = Context::new(env, console, "cswap");
    ctx.update_notice = |_, _, _, _| None;
    assert_eq!(
        execute(&ctx, &["alias".into(), "1".into(), "dev".into()]),
        0
    );
    assert!(out.take().contains("\x1b["));
}

// ---------------------------------------------------------------------------
// add / add-token / remove / disable / enable / purge

#[test]
fn add_token_stores_an_account_with_the_given_email_and_slot() {
    let h = Home::new();
    let out = h.run(&[
        "add-token",
        "sk-ant-oat01-abc",
        "--email",
        "u@example.com",
        "--slot",
        "3",
    ]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert_eq!(h.record("3")["email"], "u@example.com");
}

#[test]
fn add_token_without_email_uses_the_placeholder() {
    let h = Home::new();
    let out = h.run(&["add-token", "sk-ant-oat01-abc"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert_eq!(h.record("1")["email"], "setup-token-1@token.local");
}

#[test]
fn add_token_with_an_empty_prompt_answer_is_a_validation_error() {
    let h = Home::new();
    let out = h.run(&["add-token"]);
    assert_eq!(out.code, 1);
    assert!(
        out.err.contains("Error: Token cannot be empty"),
        "{}",
        out.err
    );
}

#[test]
fn add_with_alias_flag() {
    let h = Home::new();
    std::fs::create_dir_all(h.home().join(".claude")).unwrap();
    std::fs::write(
        h.home().join(".claude").join(".credentials.json"),
        r#"{"claudeAiOauth": {"accessToken": "tok", "refreshToken": "rt"}}"#,
    )
    .unwrap();
    std::fs::write(
        h.home().join(".claude.json"),
        r#"{"oauthAccount": {"emailAddress": "test@example.com", "accountUuid": "uuid-t"}}"#,
    )
    .unwrap();
    let out = h.run(&["add", "--alias", "dev"]);
    assert_eq!(out.code, 0, "{}\n{}", out.out, out.err);
    let record = h.record("1");
    assert_eq!(record["email"], "test@example.com");
    assert_eq!(record["alias"], "dev");
}

#[test]
fn remove_an_unknown_account_is_a_handled_error() {
    let h = Home::new();
    h.fleet(1);
    let out = h.run(&["rm", "9"]);
    assert_eq!(out.code, 1);
    assert!(out.err.starts_with("Error: "), "{}", out.err);
}

#[test]
fn disable_and_enable_toggle_the_flag() {
    let h = Home::new();
    h.fleet(2);
    let out = h.run(&["disable", "2"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert!(
        out.out
            .contains("Disabled Account-2 (account-2@example.test).")
    );
    assert_eq!(h.record("2")["disabled"], true);
    let out = h.run(&["--enable-account", "2"]);
    assert_eq!(out.code, 0);
    assert!(out.out.contains("Enabled Account-2"));
    assert!(!h.record("2").contains_key("disabled"));
}

#[test]
fn purge_with_nothing_managed_succeeds_and_skips_the_hint() {
    let h = Home::new();
    let notice: cswap::UpdateNotice = |_, inv, _, _| {
        assert!(inv.purge);
        None
    };
    let out = h.run_with(&["purge"], |c| c.update_notice = notice);
    // The confirmation reads end of input as "no".
    assert_eq!(out.code, 0, "{}", out.err);
    assert!(
        out.out.starts_with("This will remove ALL claude-swap data"),
        "{}",
        out.out
    );
    assert!(h.home().exists());
}

// ---------------------------------------------------------------------------
// unclaimed

fn stashed(h: &Home) -> String {
    let sw = h.switcher();
    sw.setup_directories().unwrap();
    sw.init_sequence_file().unwrap();
    let mut ctx = Map::new();
    ctx.insert("reason".into(), json!("consume-gate-persist-lock-failed"));
    ctx.insert("configSlot".into(), json!("2"));
    ctx.insert("consumedFp".into(), json!("fp-old"));
    sw.store()
        .write_unclaimed_credential("creds-bytes", ctx)
        .unwrap()
}

#[test]
fn unclaimed_lists_slot_and_reason_not_just_the_id() {
    let h = Home::new();
    let id = stashed(&h);
    let out = h.run(&["unclaimed"]);
    assert_eq!(out.code, 0);
    assert_eq!(
        out.out,
        format!("{id}  slot 2  consume-gate-persist-lock-failed\n")
    );
}

#[test]
fn unclaimed_purge_removes_bytes_and_row() {
    let h = Home::new();
    let id = stashed(&h);
    let out = h.run(&["unclaimed", "--purge", &id]);
    assert_eq!(out.code, 0);
    assert_eq!(out.out, format!("Purged {id}\n"));
    assert!(h.switcher().list_unclaimed_credentials().is_empty());
}

#[test]
fn unclaimed_purging_an_unknown_id_fails_loudly() {
    let h = Home::new();
    stashed(&h);
    let out = h.run(&["unclaimed", "--purge", "no-such-entry"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.err, "Error: no unclaimed entry no-such-entry\n");
}

#[test]
fn unclaimed_with_nothing_stashed() {
    let h = Home::new();
    let out = h.run(&["unclaimed"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.out, "No unclaimed credential entries\n");
}

// ---------------------------------------------------------------------------
// map / unmap

fn seed_work(h: &Home) {
    h.seed(2, "work@co.com");
}

fn mapping_store(h: &Home) -> cswap_core::mappings::MappingStore {
    cswap_core::mappings::MappingStore::new(h.env.clone(), &h.backup_root())
}

#[test]
fn map_account_to_path() {
    let h = Home::new();
    seed_work(&h);
    let target = h.home().join("proj");
    std::fs::create_dir(&target).unwrap();
    let out = h.run(&["map", "2", target.to_str().unwrap()]);
    assert_eq!(out.code, 0, "{}", out.err);
    let entry = mapping_store(&h).get(&target).unwrap();
    assert_eq!(entry["email"], "work@co.com");
    let shown = cswap_core::mappings::normalize_path(&h.env, &target);
    assert_eq!(
        out.out,
        format!("Mapped {shown} → Account-2 (work@co.com)\n")
    );
}

#[test]
fn map_nonexistent_path_warns_but_maps() {
    let h = Home::new();
    seed_work(&h);
    let target = h.home().join("not-created-yet");
    let out = h.run(&["map", "2", target.to_str().unwrap()]);
    assert_eq!(out.code, 0);
    assert!(mapping_store(&h).get(&target).is_some());
    assert!(out.out.starts_with(&format!(
        "Warning: {} is not an existing directory (mapping it anyway)\n",
        target.display()
    )));
}

#[test]
fn map_by_email_defaults_to_cwd() {
    let h = Home::new();
    seed_work(&h);
    let cwd = h.home().join("here");
    std::fs::create_dir(&cwd).unwrap();
    let out = h.run_with(&["map", "work@co.com"], |c| c.cwd = cwd.clone());
    assert_eq!(out.code, 0, "{}", out.err);
    assert!(mapping_store(&h).get(&cwd).is_some());
}

#[test]
fn map_says_what_it_replaced() {
    let h = Home::new();
    seed_work(&h);
    let target = h.home().join("proj");
    std::fs::create_dir(&target).unwrap();
    mapping_store(&h).set(&target, "old@co.com", "").unwrap();
    let out = h.run(&["map", "2", target.to_str().unwrap()]);
    assert!(
        out.out.ends_with("(work@co.com) (was old@co.com)\n"),
        "{}",
        out.out
    );
}

#[test]
fn map_unknown_account_errors() {
    let h = Home::new();
    seed_work(&h);
    let out = h.run(&["map", "999", h.home().to_str().unwrap()]);
    assert_eq!(out.code, 1);
    assert!(out.err.starts_with("Error"));
}

#[test]
fn map_list_empty() {
    let h = Home::new();
    seed_work(&h);
    let out = h.run(&["map"]);
    assert!(out.out.contains("No directory mappings yet"));
}

#[test]
fn map_list_shows_entries_and_flags_removed_accounts() {
    let h = Home::new();
    seed_work(&h);
    let a = h.home().join("a");
    let b = h.home().join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    mapping_store(&h).set(&a, "work@co.com", "").unwrap();
    mapping_store(&h).set(&b, "ghost@co.com", "").unwrap();
    let out = h.run(&["map"]);
    assert!(out.out.contains("Directory mappings"));
    assert!(out.out.contains("2: work@co.com"));
    assert!(out.out.contains("account removed"));
    assert!(!out.out.contains("[personal]"));
}

#[test]
fn unmap_removes_and_notes_a_missing_mapping() {
    let h = Home::new();
    seed_work(&h);
    let target = h.home().join("proj");
    std::fs::create_dir(&target).unwrap();
    mapping_store(&h).set(&target, "work@co.com", "").unwrap();
    let shown = cswap_core::mappings::normalize_path(&h.env, &target);
    let out = h.run(&["unmap", target.to_str().unwrap()]);
    assert_eq!(out.out, format!("Unmapped {shown}\n"));
    assert!(mapping_store(&h).get(&target).is_none());
    let out = h.run_with(&["unmap"], |c| c.cwd = target.clone());
    assert_eq!(out.code, 0);
    assert_eq!(out.out, format!("No mapping for {shown}\n"));
}

// ---------------------------------------------------------------------------
// alias

#[test]
fn alias_set_by_number_and_email_then_list_and_unset() {
    let h = Home::new();
    seed_work(&h);
    let out = h.run(&["alias", "2", "dev"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert_eq!(out.out, "Set alias 'dev' for Account 2\n");
    assert_eq!(h.record("2")["alias"], "dev");

    assert_eq!(h.run(&["alias", "work@co.com", "ops"]).code, 0);
    assert_eq!(h.record("2")["alias"], "ops");

    let out = h.run(&["alias"]);
    assert_eq!(out.out, "Aliases:\n  2: ops (work@co.com)\n");

    let out = h.run(&["alias", "2", "--unset"]);
    assert_eq!(out.out, "Removed alias for Account 2\n");
    assert!(!h.record("2").contains_key("alias"));
    assert_eq!(h.run(&["alias"]).out, "No aliases set\n");
}

#[test]
fn alias_usage_errors_exit_2() {
    let h = Home::new();
    seed_work(&h);
    for args in [
        &["alias", "2"][..],
        &["alias", "--unset"],
        &["alias", "2", "dev", "--unset"],
    ] {
        assert_eq!(h.run(args).code, 2, "{args:?}");
    }
}

#[test]
fn alias_invalid_or_unknown_is_exit_1() {
    let h = Home::new();
    seed_work(&h);
    let out = h.run(&["alias", "2", "123"]);
    assert_eq!(out.code, 1);
    assert!(out.err.starts_with("Error"));
    assert_eq!(h.run(&["alias", "999", "dev"]).code, 1);
}

#[test]
fn alias_flag_without_add_errors() {
    let h = Home::new();
    let out = h.run(&["list", "--alias", "dev"]);
    assert_eq!(out.code, 2);
    assert!(out.err.contains("--alias can only be used with 'add'"));
}

// ---------------------------------------------------------------------------
// threshold (test_account_policy_cli.py)

#[test]
fn threshold_writes_the_override_as_a_float_and_confirms() {
    let h = Home::new();
    h.fleet(3);
    let out = h.run(&["threshold", "2", "85"]);
    assert_eq!(out.code, 0, "{}", out.err);
    let value = &h.record("2")["threshold"];
    assert!(value.is_f64());
    assert_eq!(value.as_f64(), Some(85.0));
    assert_eq!(
        out.out,
        "Set Account-2 (account-2@example.test) threshold to 85%.\n"
    );
}

#[test]
fn threshold_on_a_nonexistent_slot_writes_nothing() {
    let h = Home::new();
    h.fleet(3);
    let before = h.sequence_bytes();
    let out = h.run(&["threshold", "9", "85"]);
    assert_ne!(out.code, 0);
    assert_eq!(h.sequence_bytes(), before);
}

#[test]
fn threshold_unset_removes_the_key_and_is_idempotent() {
    let h = Home::new();
    h.fleet(3);
    h.run(&["threshold", "2", "85"]);
    let out = h.run(&["threshold", "2", "--unset"]);
    assert_eq!(out.code, 0);
    assert!(!h.record("2").contains_key("threshold"));
    let policies = h.switcher().account_policies().unwrap();
    assert_eq!(
        policies.iter().find(|(n, _)| n == "2").unwrap().1.threshold,
        None
    );

    let before = h.sequence_bytes();
    let out = h.run(&["threshold", "2", "--unset"]);
    assert_eq!(out.code, 0);
    assert_eq!(h.sequence_bytes(), before);
    assert!(!out.out.trim().is_empty());

    assert_ne!(h.run(&["threshold", "2", "85", "--unset"]).code, 0);
}

#[test]
fn threshold_listing_names_the_global_default_and_every_override() {
    let h = Home::new();
    h.fleet(3);
    let out = h.run(&["threshold"]);
    assert_eq!(
        out.out,
        "Switch-away thresholds:\n  global default  90%\n  No per-account overrides set\n"
    );
    h.run(&["threshold", "3", "99.9"]);
    h.run(&["threshold", "1", "85"]);
    let out = h.run(&["threshold"]);
    assert_eq!(
        out.out,
        "Switch-away thresholds:\n  global default  90%\n  Account-1  85%\n  Account-3  99.9%\n"
    );
}

#[test]
fn threshold_accepts_an_email_or_alias_and_refuses_an_unknown_one() {
    let h = Home::new();
    h.fleet(3);
    assert_eq!(
        h.run(&["threshold", "account-2@example.test", "85"]).code,
        0
    );
    assert_eq!(h.record("2")["threshold"], 85.0);
    h.edit_record("3", |r| {
        r.insert("alias".into(), json!("dev"));
    });
    assert_eq!(h.run(&["threshold", "dev", "86"]).code, 0);
    assert_eq!(h.record("3")["threshold"], 86.0);

    let before = h.sequence_bytes();
    assert_ne!(h.run(&["threshold", "nobody@example.test", "85"]).code, 0);
    assert_eq!(h.sequence_bytes(), before);
}

#[test]
fn threshold_rejected_values_write_nothing_and_name_the_range() {
    let h = Home::new();
    h.fleet(3);
    for bad in ["20", "39.9", "0", "100", "abc", "", "9e9"] {
        let before = h.sequence_bytes();
        let out = h.run(&["threshold", "2", bad]);
        assert_ne!(out.code, 0, "{bad:?}");
        assert_eq!(h.sequence_bytes(), before, "{bad:?}");
    }
    let out = h.run(&["threshold", "2", "20"]);
    let text = format!("{}{}", out.out, out.err);
    assert!(text.contains("40") && text.contains("99.9"), "{text}");
    for good in ["40", "50", "99.9", "85.5"] {
        assert_eq!(h.run(&["threshold", "2", good]).code, 0, "{good}");
        assert_eq!(h.record("2")["threshold"].as_f64(), good.parse().ok());
    }
}

// ---------------------------------------------------------------------------
// priority

#[test]
fn priority_set_list_and_unset() {
    let h = Home::new();
    h.fleet(2);
    let out = h.run(&["priority", "2", "3"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert_eq!(
        out.out,
        "Account-2 (account-2@example.test) priority: 3 (used by priority-consume-first).\n"
    );
    assert_eq!(h.record("2")["priority"], 3);
    let out = h.run(&["priority"]);
    assert_eq!(
        out.out,
        "Account priorities (higher first; default 0):\n  \
         Account-1  account-1@example.test  0\n  \
         Account-2  account-2@example.test  3\n\
         Used only by: cswap auto --strategy priority-consume-first\n"
    );
    assert_eq!(h.run(&["priority", "2", "--unset"]).code, 0);
    assert!(!h.record("2").contains_key("priority"));
}

#[test]
fn priority_rejects_a_bad_tier_before_writing() {
    let h = Home::new();
    h.fleet(2);
    let before = h.sequence_bytes();
    let out = h.run(&["priority", "2", "high"]);
    assert_eq!(out.code, 1);
    assert!(
        out.err.starts_with("Error: priority must be an integer"),
        "{}",
        out.err
    );
    assert_eq!(h.sequence_bytes(), before);
}

// ---------------------------------------------------------------------------
// fallback

#[test]
fn fallback_marks_lists_and_unmarks() {
    let h = Home::new();
    h.fleet(3);
    let out = h.run(&["fallback", "3"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert_eq!(
        out.out,
        "Marked Account-3 (account-3@example.test) as a fallback account.\n"
    );
    assert_eq!(h.record("3")["fallback"], true);

    // Again: already in that state, nothing written.
    let before = h.sequence_bytes();
    let out = h.run(&["fallback", "account-3@example.test"]);
    assert_eq!(out.code, 0);
    assert_eq!(
        out.out,
        "Account-3 (account-3@example.test) is already a fallback account.\n"
    );
    assert_eq!(h.sequence_bytes(), before);

    let out = h.run(&["fallback"]);
    assert_eq!(out.code, 0);
    assert_eq!(
        out.out,
        "Fallback accounts (used only when no other account has headroom):\n  \
         Account-1  account-1@example.test  primary\n  \
         Account-2  account-2@example.test  primary\n  \
         Account-3  account-3@example.test  fallback\n\
         Read by: cswap auto and cswap switch\n"
    );

    let out = h.run(&["fallback", "3", "--unset"]);
    assert_eq!(out.code, 0);
    assert!(
        out.out
            .starts_with("Unmarked Account-3 (account-3@example.test) as a fallback account.\n")
    );
    assert!(!h.record("3").contains_key("fallback"));
}

#[test]
fn fallback_on_the_active_account_says_it_stays_live() {
    let h = Home::new();
    h.fleet(2);
    let out = h.run(&["fallback", "1"]);
    assert!(out.out.contains("It is the active account"), "{}", out.out);
}

#[test]
fn fallback_unknown_account_is_a_handled_error_and_writes_nothing() {
    let h = Home::new();
    h.fleet(2);
    let before = h.sequence_bytes();
    let out = h.run(&["fallback", "9"]);
    assert_eq!(out.code, 1);
    assert!(out.out.is_empty());
    assert!(out.err.starts_with("Error: "), "{}", out.err);
    assert_eq!(h.sequence_bytes(), before);
    assert_eq!(h.run(&["fallback", "nobody@x.test", "--unset"]).code, 1);
}

#[test]
fn fallback_with_nothing_managed_is_a_handled_error() {
    let h = Home::new();
    let out = h.run(&["fallback", "1"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.err, "Error: No accounts are managed yet\n");
}

#[test]
fn fallback_unset_without_an_account_is_a_usage_error() {
    let h = Home::new();
    assert_eq!(h.run(&["fallback", "--unset"]).code, 2);
}

/// 2026-01-01T00:00:00Z, the sandbox's fake clock.
const T0: f64 = 1_767_225_600.0;

fn history(h: &Home, ts: f64, from: Option<&str>, to: &str, to_fallback: bool, trigger: &str) {
    let record = cswap_core::switch_history::SwitchRecord {
        ts,
        from: from.map(str::to_owned),
        from_email: from.map(|n| format!("account-{n}@example.test")),
        to: to.into(),
        to_email: format!("account-{to}@example.test"),
        trigger: trigger.into(),
        from_fallback: !to_fallback && from.is_some(),
        to_fallback,
        detail: to_fallback.then(|| "#1 5h 96% (line 90%)".to_owned()),
    };
    cswap_core::switch_history::append(&h.env, &h.backup_root(), &record).unwrap();
}

fn live(h: &Home, email: &str) {
    std::fs::write(
        h.home().join(".claude.json"),
        json!({"oauthAccount": {"emailAddress": email, "organizationUuid": "",
            "organizationName": ""}})
        .to_string(),
    )
    .unwrap();
}

#[test]
fn fallback_report_reads_the_switch_history() {
    let h = Home::new();
    h.fleet(3);
    h.run(&["fallback", "3"]);
    // Two hours on 3 earlier today, then back; on 3 again for the last 72m.
    history(&h, T0 - 5.0 * 3600.0, Some("1"), "3", true, "proactive");
    history(
        &h,
        T0 - 3.0 * 3600.0,
        Some("3"),
        "1",
        false,
        "fallback-return",
    );
    history(&h, T0 - 72.0 * 60.0, Some("1"), "3", true, "at-limit");
    live(&h, "account-3@example.test");

    let out = h.run(&["fallback", "--report", "--json"]);
    assert_eq!(out.code, 0, "{}", out.err);
    let r = parse_json(&out.out);
    assert_eq!(r["schemaVersion"], 1);
    assert_eq!(r["active"], true);
    assert_eq!(r["activeAccountNumber"], 3);
    assert_eq!(r["currentStintSeconds"], 72 * 60);
    assert_eq!(r["last7dSeconds"], 2 * 3600 + 72 * 60);
    assert_eq!(r["entries7d"], 2);
    assert_eq!(r["lastEntry"]["trigger"], "at-limit");
    assert_eq!(r["lastEntry"]["from"], 1);
    assert_eq!(r["fallbackAccounts"], json!([3]));

    let out = h.run(&["fallback", "--report"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert!(out.out.starts_with("Fallback usage:\n"), "{}", out.out);
    assert!(
        out.out
            .contains("  Now:          on Account-3 (account-3@example.test) for 1h 12m\n"),
        "{}",
        out.out
    );
    assert!(
        out.out.contains("  Last 7 days:  3h 12m in 2 entries\n"),
        "{}",
        out.out
    );
    assert!(
        out.out
            .contains("Account-1 -> Account-3 (account-3@example.test)  at-limit")
    );
    assert!(out.out.contains("#1 5h 96% (line 90%)"));

    // status and list carry the summary.
    let status = parse_json(&h.run(&["status", "--json"]).out);
    assert_eq!(status["fallback"]["active"], true);
    assert_eq!(status["fallback"]["last7dSeconds"], 2 * 3600 + 72 * 60);
    assert_eq!(status["fallback"]["entries7d"], 2);
}

#[test]
fn fallback_report_reset_starts_the_since_reset_totals() {
    let h = Home::new();
    h.fleet(3);
    h.run(&["fallback", "3"]);
    history(&h, T0 - 5.0 * 3600.0, Some("1"), "3", true, "proactive");
    history(
        &h,
        T0 - 3.0 * 3600.0,
        Some("3"),
        "1",
        false,
        "fallback-return",
    );
    let r = parse_json(&h.run(&["fallback", "--report", "--json"]).out);
    assert_eq!(r["sinceResetSeconds"], 2 * 3600);
    assert_eq!(r["resetAt"], Value::Null);
    let r = parse_json(&h.run(&["fallback", "--report", "--reset", "--json"]).out);
    assert_eq!(r["sinceResetSeconds"], 0);
    assert_eq!(r["entriesSinceReset"], 0);
    assert_eq!(r["resetAt"], "2026-01-01T00:00:00Z");
    // The rolling window is untouched.
    assert_eq!(r["last7dSeconds"], 2 * 3600);
}

#[test]
fn fallback_report_flags_are_checked() {
    let h = Home::new();
    assert_eq!(h.run(&["fallback", "3", "--report"]).code, 2);
    assert_eq!(h.run(&["fallback", "--json"]).code, 2);
    assert_eq!(h.run(&["fallback", "--reset"]).code, 2);
}

// ---------------------------------------------------------------------------
// current

#[test]
fn current_prints_number_email_and_alias() {
    let h = Home::new();
    h.fleet(2);
    live(&h, "account-2@example.test");
    let out = h.run(&["current"]);
    assert_eq!(
        (out.code, out.out.as_str()),
        (0, "2 account-2@example.test\n")
    );
    h.run(&["alias", "2", "bob"]);
    assert_eq!(h.run(&["current"]).out, "2 account-2@example.test (bob)\n");
    assert_eq!(h.run(&["current", "--field", "number"]).out, "2\n");
    assert_eq!(
        h.run(&["current", "--field", "email"]).out,
        "account-2@example.test\n"
    );
    assert_eq!(h.run(&["current", "--field", "alias"]).out, "bob\n");
    assert_eq!(h.run(&["current", "--field", "org-uuid"]).out, "\n");
}

#[test]
fn current_json_shape() {
    let h = Home::new();
    h.fleet(2);
    h.run(&["fallback", "2"]);
    live(&h, "account-2@example.test");
    let out = h.run(&["current", "--json"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert_eq!(
        parse_json(&out.out),
        json!({"schemaVersion": 1, "number": 2, "email": "account-2@example.test",
            "alias": null, "organizationName": "", "organizationUuid": "",
            "fallback": true, "managed": true})
    );
}

#[test]
fn current_unmanaged_login_prints_its_email() {
    let h = Home::new();
    h.fleet(1);
    live(&h, "stranger@example.test");
    let out = h.run(&["current"]);
    assert_eq!((out.code, out.out.as_str()), (0, "stranger@example.test\n"));
    let j = parse_json(&h.run(&["current", "--json"]).out);
    assert_eq!(j["managed"], false);
    assert_eq!(j["number"], Value::Null);
    assert_eq!(j["email"], "stranger@example.test");
    assert_eq!(h.run(&["current", "--field", "number"]).out, "\n");
}

#[test]
fn current_with_no_login_exits_1() {
    let h = Home::new();
    let out = h.run(&["current"]);
    assert_eq!(out.code, 1);
    assert!(out.out.is_empty());
    assert_eq!(out.err, "Error: No active Claude account\n");
    let out = h.run(&["current", "--json"]);
    assert_eq!(out.code, 1);
    let j = parse_json(&out.out);
    assert_eq!(j["error"]["type"], "NoActiveAccountError");
    assert_eq!(j["schemaVersion"], 1);
}

#[test]
fn current_takes_no_lock_and_writes_nothing() {
    let h = Home::new();
    h.fleet(2);
    live(&h, "account-1@example.test");
    // Hold cswap's account lock: current must not wait on it.
    let lock = cswap_core::locking::FileLock::hold(
        &h.env,
        &h.backup_root().join(".lock"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    let before = h.sequence_bytes();
    let started = std::time::Instant::now();
    let out = h.run(&["current"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(h.sequence_bytes(), before);
    assert!(!h.backup_root().join("logs").exists());
    drop(lock);
}

#[test]
fn current_rejects_a_bad_field_and_json_with_field() {
    let h = Home::new();
    let out = h.run(&["current", "--field", "nope"]);
    assert_eq!(out.code, 2);
    assert!(
        out.err.contains("argument --field: invalid choice: 'nope'"),
        "{}",
        out.err
    );
    assert_eq!(h.run(&["current", "--json", "--field", "email"]).code, 2);
}

// ---------------------------------------------------------------------------
// swap / move

#[test]
fn swap_prints_both_slots_in_order() {
    let h = Home::new();
    h.fleet(2);
    let out = h.run(&["swap", "2", "1"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert_eq!(
        out.out,
        "Swapped Account 2 and Account 1:\n  1: account-2@example.test\n  2: account-1@example.test\n"
    );
}

#[test]
fn move_to_an_empty_slot_and_onto_itself() {
    let h = Home::new();
    h.fleet(2);
    let out = h.run(&["move", "2", "5"]);
    assert_eq!(out.code, 0, "{}", out.err);
    assert_eq!(out.out, "Moved account-2@example.test to slot 5\n");
    let out = h.run(&["move", "account-2@example.test", "5"]);
    assert_eq!(out.out, "Already in slot 5: account-2@example.test\n");
    let out = h.run(&["move", "5", "1"]);
    assert_eq!(
        out.out,
        "Swapped Account 5 and Account 1:\n  1: account-2@example.test\n  5: account-1@example.test\n"
    );
}

#[test]
fn swap_with_nothing_managed_is_a_handled_error() {
    let h = Home::new();
    let out = h.run(&["swap", "1", "2"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.err, "Error: No accounts are managed yet\n");
}

// ---------------------------------------------------------------------------
// config (test_config_cli.py)

const ALL_KEYS: [&str; 17] = [
    "autoswitch.threshold",
    "autoswitch.weeklyThreshold",
    "autoswitch.intervalSeconds",
    "autoswitch.cooldownSeconds",
    "autoswitch.hysteresisPct",
    "autoswitch.strategy",
    "autoswitch.includeApiKeyAccounts",
    "autoswitch.unhealthyTicks",
    "autoswitch.model",
    "autoswitch.fallbackReturnPct",
    "ui.theme",
    "ui.orgTag",
    "run.shareHistory",
    "updates.check",
    "usage.headerProbe",
    "usage.fableProbe",
    "usage.requestLog",
];

#[test]
fn config_lists_all_keys_as_defaults() {
    let h = Home::new();
    let out = h.run(&["config"]);
    assert_eq!(out.code, 0);
    for key in ALL_KEYS {
        assert!(out.out.contains(key), "{key}");
    }
    assert_eq!(out.out.matches("(default)").count(), 17);
}

#[test]
fn config_sets_and_bounds_fallback_return_pct() {
    let h = Home::new();
    assert_eq!(
        h.run(&["config", "set", "autoswitch.fallbackReturnPct", "0"])
            .code,
        0
    );
    assert_eq!(
        cswap_core::settings::load_settings(&h.backup_root()).fallback_return_pct,
        Some(0.0)
    );
    let out = h.run(&["config", "set", "autoswitch.fallbackReturnPct", "60"]);
    assert_eq!(out.code, 1);
    assert!(out.err.contains("must be between 0 and 50"), "{}", out.err);
    assert_eq!(
        h.run(&["config", "unset", "autoswitch.fallbackReturnPct"])
            .code,
        0
    );
    assert_eq!(
        cswap_core::settings::load_settings(&h.backup_root()).fallback_return_pct,
        None
    );
}

#[test]
fn config_set_key_not_marked_default_even_when_equal_to_it() {
    let h = Home::new();
    h.run(&["config", "set", "autoswitch.cooldownSeconds", "600"]);
    h.run(&["config", "set", "autoswitch.threshold", "90"]);
    let out = h.run(&["config"]);
    let line = |needle: &str| {
        out.out
            .lines()
            .find(|l| l.contains(needle))
            .unwrap()
            .to_string()
    };
    assert!(line("cooldownSeconds").contains("600"));
    assert!(!line("cooldownSeconds").contains("(default)"));
    assert!(!line("autoswitch.threshold").contains("(default)"));
}

#[test]
fn config_json_list() {
    let h = Home::new();
    let out = h.run(&["config", "--json"]);
    assert_eq!(out.code, 0);
    let payload = parse_json(&out.out);
    assert_eq!(payload["schemaVersion"], 1);
    assert!(payload["path"].as_str().unwrap().ends_with("settings.json"));
    let settings = payload["settings"].as_array().unwrap();
    assert_eq!(settings.len(), 17);
    let by_key = |k: &str| settings.iter().find(|e| e["key"] == k).unwrap().clone();
    assert_eq!(by_key("autoswitch.threshold")["value"], json!(90.0));
    assert_eq!(by_key("autoswitch.threshold")["isSet"], false);
    assert_eq!(by_key("autoswitch.weeklyThreshold")["value"], Value::Null);
    assert_eq!(by_key("autoswitch.fallbackReturnPct")["value"], Value::Null);
    assert_eq!(by_key("autoswitch.includeApiKeyAccounts")["value"], false);
    assert_eq!(by_key("updates.check")["value"], true);
    assert_eq!(payload["unrecognized"], json!([]));
    assert!(
        out.out.contains("\"value\": 90.0"),
        "floats keep Python's repr"
    );
}

#[test]
fn config_list_warns_about_keys_nothing_reads() {
    let h = Home::new();
    let path = h.settings_file();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"schemaVersion": 1, "autoswitch": {"threshold": 98.0, "hysteresisPCT": 5, "futureKnob": true}}"#,
    )
    .unwrap();
    let out = h.run(&["config"]);
    assert_eq!(out.code, 0);
    let hysteresis = out
        .out
        .lines()
        .find(|l| l.contains("hysteresisPct"))
        .unwrap();
    assert!(hysteresis.contains("(default)"));
    assert!(!out.out.contains("hysteresisPCT"));
    assert!(out.err.contains(
        "settings.json: 'autoswitch.hysteresisPCT' is not a key this version reads, so it has \
         no effect; did you mean autoswitch.hysteresisPct?"
    ));
    assert!(out.err.contains(
        "settings.json: 'autoswitch.futureKnob' is not a key this version reads, so it has no \
         effect"
    ));
    assert!(!out.err.contains("did you mean autoswitch.futureKnob"));
}

#[test]
fn config_list_is_quiet_when_every_key_is_read() {
    let h = Home::new();
    h.run(&["config", "set", "autoswitch.threshold", "80"]);
    let out = h.run(&["config"]);
    assert_eq!(out.code, 0);
    assert!(!out.err.contains("settings.json"));
}

#[test]
fn config_json_list_names_keys_nothing_reads() {
    let h = Home::new();
    let path = h.settings_file();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"autoSwitch": {"threshold": 70}, "autoswitch": {"cooldownSecond": 600, "futureKnob": true}}"#,
    )
    .unwrap();
    let out = h.run(&["config", "--json"]);
    assert_eq!(out.code, 0);
    assert!(!out.err.contains("settings.json"));
    let payload = parse_json(&out.out);
    assert_eq!(
        payload["unrecognized"],
        json!([
            {"key": "autoSwitch", "suggestion": "autoswitch"},
            {"key": "autoswitch.cooldownSecond", "suggestion": "autoswitch.cooldownSeconds"},
            {"key": "autoswitch.futureKnob", "suggestion": null},
        ])
    );
}

#[test]
fn config_set_then_get_writes_only_that_key() {
    let h = Home::new();
    let out = h.run(&["config", "set", "autoswitch.threshold", "80"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.out, "autoswitch.threshold = 80\n");
    let out = h.run(&["config", "get", "autoswitch.threshold"]);
    assert_eq!(out.out, "80\n");
    let raw = parse_json(&std::fs::read_to_string(h.settings_file()).unwrap());
    let keys: Vec<&String> = raw.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["schemaVersion", "autoswitch"]);
    assert_eq!(raw["autoswitch"], json!({"threshold": 80.0}));
}

#[test]
fn config_set_bool_words() {
    let h = Home::new();
    let out = h.run(&["config", "set", "autoswitch.includeApiKeyAccounts", "no"]);
    assert_eq!(out.code, 0);
    assert!(out.out.contains("= false"));
    let raw = parse_json(&std::fs::read_to_string(h.settings_file()).unwrap());
    assert_eq!(raw["autoswitch"]["includeApiKeyAccounts"], false);
}

#[test]
fn config_fable_probe_alone_says_it_needs_the_header_probe() {
    let h = Home::new();
    let out = h.run(&["config", "set", "usage.fableProbe", "true"]);
    assert_eq!(out.code, 0);
    assert!(out.out.contains("usage.fableProbe = true"));
    assert!(
        out.err
            .contains("does nothing until usage.headerProbe is true")
    );
    let out = h.run(&["config", "set", "usage.headerProbe", "true"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.err, "");
}

#[test]
fn config_set_preserves_unknown_keys() {
    let h = Home::new();
    let path = h.settings_file();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"schemaVersion": 1, "futureSection": {"x": 1}, "autoswitch": {"threshold": 80, "futureKnob": true}}"#,
    )
    .unwrap();
    assert_eq!(
        h.run(&["config", "set", "autoswitch.threshold", "70"]).code,
        0
    );
    let raw = parse_json(&std::fs::read_to_string(&path).unwrap());
    assert_eq!(raw["futureSection"], json!({"x": 1}));
    assert_eq!(raw["autoswitch"]["futureKnob"], true);
    assert_eq!(raw["autoswitch"]["threshold"], 70.0);
}

#[test]
fn config_get_json_trailing_and_leading_flag() {
    let h = Home::new();
    h.run(&["config", "set", "autoswitch.threshold", "80"]);
    for args in [
        &["config", "get", "autoswitch.threshold", "--json"][..],
        &["config", "--json", "get", "autoswitch.threshold"],
    ] {
        let out = h.run(args);
        assert_eq!(out.code, 0);
        assert_eq!(
            parse_json(&out.out),
            json!({"schemaVersion": 1, "key": "autoswitch.threshold", "value": 80.0, "isSet": true})
        );
    }
}

#[test]
fn config_validation_errors_exit_1() {
    let h = Home::new();
    for (args, needle) in [
        (
            &["config", "set", "autoswitch.threshold", "30"][..],
            "between 40 and 99.9",
        ),
        (
            &["config", "set", "autoswitch.threshold", "39.9"],
            "between 40 and 99.9",
        ),
        (
            &["config", "set", "autoswitch.bogus", "1"],
            "unknown setting",
        ),
        (
            &["config", "set", "autoswitch.includeApiKeyAccounts", "falsy"],
            "true or false",
        ),
        (
            &["config", "set", "autoswitch.threshold", "high"],
            "expects a number",
        ),
        (
            &["config", "set", "autoswitch.unhealthyTicks", "3.5"],
            "expects an integer",
        ),
        (
            &["config", "set", "autoswitch.strategy", "chaos"],
            "must be one of: best",
        ),
    ] {
        let out = h.run(args);
        assert_eq!(out.code, 1, "{args:?}");
        assert!(out.err.contains(needle), "{args:?}: {}", out.err);
        assert!(out.err.starts_with("Error: "));
    }
    assert!(
        h.run(&["config", "set", "autoswitch.bogus", "1"])
            .err
            .contains("autoswitch.threshold")
    );
    assert_eq!(
        h.run(&["config", "set", "autoswitch.threshold", "40"]).code,
        0
    );
}

#[test]
fn config_unknown_key_json_error_envelope() {
    let h = Home::new();
    let out = h.run(&["config", "--json", "get", "autoswitch.bogus"]);
    assert_eq!(out.code, 1);
    let payload = parse_json(&out.out);
    assert_eq!(payload["schemaVersion"], 1);
    assert_eq!(payload["error"]["type"], "ConfigError");
    assert!(
        payload["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown setting")
    );
}

#[test]
fn config_corrupt_file_set_exits_1_and_leaves_file_untouched() {
    let h = Home::new();
    let path = h.settings_file();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{not json").unwrap();
    let out = h.run(&["config", "set", "autoswitch.threshold", "80"]);
    assert_eq!(out.code, 1);
    assert!(out.err.contains("not valid JSON"), "{}", out.err);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
}

#[test]
fn config_usage_errors_exit_2() {
    let h = Home::new();
    assert_eq!(h.run(&["config", "set", "autoswitch.threshold"]).code, 2);
    assert_eq!(h.run(&["config", "frobnicate"]).code, 2);
    assert_eq!(
        h.run(&["config", "--json", "set", "autoswitch.threshold", "80"])
            .code,
        2
    );
}

#[test]
fn config_unset_restores_default_and_drops_the_empty_section() {
    let h = Home::new();
    h.run(&["config", "set", "autoswitch.threshold", "80"]);
    let out = h.run(&["config", "unset", "autoswitch.threshold"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.out, "autoswitch.threshold unset (default: 90)\n");
    assert_eq!(
        h.run(&["config", "get", "autoswitch.threshold"]).out,
        "90\n"
    );
    let raw = parse_json(&std::fs::read_to_string(h.settings_file()).unwrap());
    assert!(raw.get("autoswitch").is_none());
}

#[test]
fn config_unset_with_an_overlay_reports_the_base_value() {
    let h = Home::new();
    let path = h.settings_file();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"{"autoswitch": {"threshold": 80}}"#).unwrap();
    std::fs::write(
        path.with_file_name("settings.local.json"),
        r#"{"autoswitch": {"threshold": 70}}"#,
    )
    .unwrap();
    let out = h.run(&["config", "unset", "autoswitch.threshold"]);
    assert_eq!(out.code, 0);
    assert!(
        out.out.contains("80") && !out.out.contains("default"),
        "{}",
        out.out
    );
    assert_eq!(
        h.run(&["config", "get", "autoswitch.threshold"]).out,
        "80\n"
    );
    let out = h.run(&["config", "unset", "autoswitch.threshold"]);
    assert_eq!(out.code, 0);
    assert!(out.err.contains("set in settings.json") && out.err.contains("does not write"));
}

#[test]
fn config_unset_when_not_set_is_a_noop() {
    let h = Home::new();
    let out = h.run(&["config", "unset", "autoswitch.threshold"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.err, "autoswitch.threshold is not set; nothing to do\n");
}

#[test]
fn config_path_names_the_file_a_write_lands_in() {
    let h = Home::new();
    let path = h.settings_file();
    assert_eq!(path.file_name().unwrap(), "settings.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path.with_file_name("settings.local.json"), "{}").unwrap();
    assert_eq!(
        h.settings_file().file_name().unwrap(),
        "settings.local.json"
    );
    let out = h.run(&["config", "--json"]);
    assert!(
        parse_json(&out.out)["path"]
            .as_str()
            .unwrap()
            .ends_with("settings.local.json")
    );
}

#[test]
fn config_set_false_over_a_base_zero_reads_false() {
    let h = Home::new();
    let path = h.settings_file();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"{"updates": {"check": 0}}"#).unwrap();
    std::fs::write(path.with_file_name("settings.local.json"), "{}").unwrap();
    assert_eq!(h.run(&["config", "set", "updates.check", "false"]).code, 0);
    assert_eq!(h.run(&["config", "get", "updates.check"]).out, "false\n");
}

#[test]
fn weekly_threshold_round_trip_and_errors() {
    let h = Home::new();
    let out = h.run(&["config", "set", "autoswitch.weeklyThreshold", "970"]);
    assert_eq!(out.code, 1);
    assert!(out.err.contains("between 50 and 99.9"));
    let out = h.run(&["config", "set", "autoswitch.weeklyThreshold", "banana"]);
    assert_eq!(out.code, 1);
    assert!(out.err.contains("expects a number"));
    assert!(
        out.err
            .contains("cswap config unset autoswitch.weeklyThreshold")
    );
    assert!(!h.settings_file().exists());

    assert_eq!(
        h.run(&["config", "set", "autoswitch.weeklyThreshold", "97"])
            .code,
        0
    );
    assert!(
        h.run(&["config", "get", "autoswitch.weeklyThreshold"])
            .out
            .contains("97")
    );
    let out = h.run(&["config", "get", "--json", "autoswitch.weeklyThreshold"]);
    assert_eq!(parse_json(&out.out)["value"], 97.0);
    let out = h.run(&["config", "unset", "autoswitch.weeklyThreshold"]);
    assert!(out.out.contains("(none)"));
    let out = h.run(&["config", "get", "--json", "autoswitch.weeklyThreshold"]);
    assert_eq!(parse_json(&out.out)["value"], Value::Null);
}

#[test]
fn priority_set_by_email_lists_it_and_leaves_the_strategy_alone() {
    let h = Home::new();
    h.fleet(2);
    assert_eq!(
        h.run(&["priority", "account-2@example.test", "100"]).code,
        0
    );
    assert_eq!(h.record("2")["priority"], 100);
    let out = h.run(&["priority"]);
    assert!(
        out.out.contains("account-2@example.test  100"),
        "{}",
        out.out
    );
    let settings = cswap_core::settings::load_settings(&h.backup_root());
    assert_eq!(settings.strategy, "best");
    assert_eq!(h.run(&["priority", "2", "--unset"]).code, 0);
    assert!(!h.record("2").contains_key("priority"));
    // Setting the default on an account without a tier writes nothing.
    let before = h.sequence_bytes();
    assert_eq!(h.run(&["priority", "2", "0"]).code, 0);
    assert_eq!(h.sequence_bytes(), before);
}

#[test]
fn priority_invalid_values_write_nothing() {
    let h = Home::new();
    h.fleet(2);
    let before = h.sequence_bytes();
    for value in ["-1", "1001", "1.5", "bad", "NaN"] {
        let out = h.run(&["priority", "2", value]);
        assert_ne!(out.code, 0, "{value}");
        assert_eq!(h.sequence_bytes(), before, "{value}");
    }
}

#[test]
fn priority_by_alias_and_unknown_identifier() {
    let h = Home::new();
    h.fleet(2);
    assert_eq!(h.run(&["alias", "2", "work"]).code, 0);
    assert_eq!(h.run(&["priority", "work", "20"]).code, 0);
    assert_eq!(h.record("2")["priority"], 20);
    let before = h.sequence_bytes();
    assert_ne!(h.run(&["priority", "missing@example.test", "20"]).code, 0);
    assert_eq!(h.sequence_bytes(), before);
}

// ---------------------------------------------------------------------------
// auto

mod auto {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use cswap::auto::{AutoRunner, EngineSpec, EventSink};
    use cswap_core::autoswitch::{AutoSwitchEvent, EventKind, TickOutcome};
    use cswap_core::settings::AutoSwitchSettings;
    use cswap_core::usage_store::UsageStore;

    use super::*;

    /// What the fake engine was built with, and what its tick does.
    #[derive(Default)]
    struct Fake {
        outcome: Option<TickOutcome>,
        emit: Vec<EventKind>,
        built: Vec<(AutoSwitchSettings, bool)>,
    }

    thread_local! {
        static FAKE: RefCell<Fake> = RefCell::new(Fake::default());
    }

    /// `TestAutoCommand.FakeEngine`.
    struct FakeEngine {
        outcome: TickOutcome,
        emit: Vec<EventKind>,
        on_event: EventSink,
    }

    impl AutoRunner for FakeEngine {
        fn tick(&self) -> TickOutcome {
            for kind in &self.emit {
                (self.on_event)(&AutoSwitchEvent {
                    ts: "2026-01-01T00:00:00Z".into(),
                    kind: kind.clone(),
                });
            }
            self.outcome
        }
        fn run_loop(&self) -> i32 {
            0
        }
        fn stop(&self) {}
    }

    fn fake_engine(spec: EngineSpec) -> Arc<dyn AutoRunner> {
        FAKE.with(|f| {
            let mut f = f.borrow_mut();
            f.built.push((spec.settings.clone(), spec.dry_run));
            Arc::new(FakeEngine {
                outcome: f.outcome.unwrap_or(TickOutcome::NoAction),
                emit: f.emit.clone(),
                on_event: spec.on_event,
            })
        })
    }

    fn setup(outcome: Option<TickOutcome>, emit: Vec<EventKind>) {
        FAKE.with(|f| {
            *f.borrow_mut() = Fake {
                outcome,
                emit,
                built: Vec::new(),
            }
        });
    }

    fn built() -> Vec<(AutoSwitchSettings, bool)> {
        FAKE.with(|f| f.borrow().built.clone())
    }

    fn run_fake(h: &Home, args: &[&str]) -> Out {
        let argv: Vec<&str> = std::iter::once("auto")
            .chain(args.iter().copied())
            .collect();
        h.run_with(&argv, |c| c.auto_engine = fake_engine)
    }

    fn write_settings(h: &Home, autoswitch: Value) {
        std::fs::create_dir_all(h.backup_root()).unwrap();
        std::fs::write(
            h.backup_root().join("settings.json"),
            pyjson::dumps(&json!({"schemaVersion": 1, "autoswitch": autoswitch})),
        )
        .unwrap();
    }

    #[test]
    fn once_exit_code_is_the_tick_outcome() {
        let h = Home::new();
        for (outcome, code) in [
            (TickOutcome::Switched, 0),
            (TickOutcome::Error, 1),
            (TickOutcome::NoAction, 2),
            (TickOutcome::Blocked, 3),
        ] {
            setup(Some(outcome), vec![]);
            assert_eq!(run_fake(&h, &["--once"]).code, code, "{outcome:?}");
        }
    }

    #[test]
    fn loop_mode_returns_the_loop_exit_and_announces_itself() {
        let h = Home::new();
        setup(None, vec![]);
        let out = run_fake(&h, &[]);
        assert_eq!(out.code, 0);
        assert_eq!(built().len(), 1);
        assert_eq!(
            out.out,
            "Auto-switch running: threshold 90%, every 60s — Ctrl-C to stop\n"
        );

        write_settings(&h, json!({"weeklyThreshold": 97.5}));
        let out = run_fake(&h, &["--dry-run", "--threshold", "85.5"]);
        assert_eq!(
            out.out,
            "Auto-switch running: threshold 85.5%, weekly 97.5%, every 60s (dry-run) — \
             Ctrl-C to stop\n"
        );
        // JSON mode keeps stdout to events.
        assert!(run_fake(&h, &["--json"]).out.is_empty());
    }

    #[test]
    fn flags_override_settings_json() {
        let h = Home::new();
        write_settings(&h, json!({"threshold": 80.0, "cooldownSeconds": 42.0}));
        setup(None, vec![]);
        run_fake(&h, &["--once", "--threshold", "60"]);
        let (settings, _) = built().pop().unwrap();
        assert_eq!(settings.threshold, 60.0); // CLI wins
        assert_eq!(settings.cooldown_seconds, 42.0); // settings.json kept
    }

    #[test]
    fn weekly_threshold_flag_overrides_settings_json() {
        let h = Home::new();
        write_settings(&h, json!({"threshold": 90.0, "weeklyThreshold": 95.0}));
        setup(None, vec![]);
        run_fake(&h, &["--once", "--weekly-threshold", "97"]);
        let (settings, _) = built().pop().unwrap();
        assert_eq!(settings.weekly_threshold, Some(97.0));
        assert_eq!(settings.threshold, 90.0);
    }

    /// Both lines come from the one settings object the engine holds:
    /// `--threshold 85` must not drop a configured weekly line.
    #[test]
    fn threshold_flag_keeps_the_configured_weekly_line() {
        let h = Home::new();
        write_settings(&h, json!({"threshold": 90.0, "weeklyThreshold": 97.0}));
        setup(None, vec![]);
        run_fake(&h, &["--once", "--threshold", "85"]);
        let (settings, _) = built().pop().unwrap();
        assert_eq!(
            (settings.threshold, settings.weekly_threshold),
            (85.0, Some(97.0))
        );
    }

    #[test]
    fn the_other_flags_reach_the_engine() {
        let h = Home::new();
        setup(None, vec![]);
        run_fake(
            &h,
            &[
                "--once",
                "--dry-run",
                "--model",
                "Fable",
                "--strategy",
                "priority-consume-first",
                "--include-api-key-accounts",
                "--cooldown",
                "120",
                "--interval",
                "30",
            ],
        );
        let (settings, dry_run) = built().pop().unwrap();
        assert!(dry_run);
        assert_eq!(settings.model.as_deref(), Some("Fable"));
        assert_eq!(settings.strategy, "priority-consume-first");
        assert!(settings.include_api_key_accounts);
        assert_eq!(settings.cooldown_seconds, 120.0);
        assert_eq!(settings.interval_seconds, 30.0);
        run_fake(&h, &["--once"]);
        assert!(!built().pop().unwrap().1);
    }

    #[test]
    fn json_stdout_is_pure_jsonl() {
        let h = Home::new();
        let no_switch = |reason: &str| EventKind::NoSwitch {
            reason: reason.into(),
            detail: String::new(),
        };
        setup(
            Some(TickOutcome::NoAction),
            vec![no_switch("below-threshold"), no_switch("cooldown")],
        );
        let out = run_fake(&h, &["--once", "--json"]);
        assert_eq!(out.code, 2);
        assert!(out.err.is_empty(), "{}", out.err);
        let lines: Vec<&str> = out.out.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let payload = parse_json(line);
            assert_eq!(payload["event"], "no-switch");
            assert_eq!(payload["schemaVersion"], 1);
            assert_eq!(line, pyjson::dumps(&payload)); // one compact object
        }
    }

    #[test]
    fn human_lines_are_stamped_per_event() {
        let h = Home::new();
        let account = |n: i64, email: &str| Some(json!({"number": n, "email": email}));
        setup(
            Some(TickOutcome::Switched),
            vec![
                EventKind::NoSwitch {
                    reason: "staying-on-fallback".into(),
                    detail: "no primary account is below its switch lines with room to spare"
                        .into(),
                },
                EventKind::Switch {
                    trigger: "fallback-return".into(),
                    from: account(3, "c@example.com"),
                    to: account(1, "a@example.com"),
                    warnings: vec![],
                    dry_run: false,
                },
                EventKind::ConfigWarning {
                    message: "autoswitch.model: Fabel matches no account's usage windows".into(),
                },
            ],
        );
        let out = run_fake(&h, &["--once"]);
        assert_eq!(out.code, 0);
        let lines: Vec<&str> = out.out.lines().collect();
        let bodies: Vec<&str> = lines
            .iter()
            .map(|l| {
                let (stamp, body) = l.split_once("  ").unwrap();
                assert_eq!(stamp.len(), 8, "{l}");
                assert!(stamp.chars().all(|c| c.is_ascii_digit() || c == ':'), "{l}");
                body
            })
            .collect();
        assert_eq!(
            bodies,
            [
                "no switch: staying-on-fallback (no primary account is below its switch \
                 lines with room to spare)",
                "Switched Account-3 -> Account-1 (a@example.com) (fallback-return)",
                "warning: autoswitch.model: Fabel matches no account's usage windows",
            ]
        );
    }

    #[test]
    fn unknown_flag_is_a_usage_error() {
        let h = Home::new();
        assert_eq!(run_fake(&h, &["--bogus"]).code, 2);
    }

    #[test]
    fn auto_help() {
        let h = Home::new();
        let out = run_fake(&h, &["--help"]);
        assert_eq!(out.code, 0);
        assert!(out.out.contains("--once"));
        assert!(out.out.contains("Exit codes"));
        assert!(out.out.contains("--weekly-threshold"));
        assert!(out.out.contains("switch at 90% used")); // the epilog's % renders literally
        assert!(h.run(&["--help"]).out.contains("auto"));
    }

    /// A legacy backup root beside a populated XDG one is a collision the
    /// switcher refuses to resolve: a handled error, compact in JSON mode.
    #[test]
    fn switcher_error_exits_1() {
        let h = Home::new();
        h.fleet(1);
        let legacy = h.home().join(".claude-swap-backup");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("sequence.json"), "{}").unwrap();
        setup(None, vec![]);

        let out = run_fake(&h, &["--once"]);
        assert_eq!(out.code, 1);
        assert!(out.out.is_empty());
        assert!(out.err.starts_with("Error: "), "{}", out.err);

        let out = run_fake(&h, &["--once", "--json"]);
        assert_eq!(out.code, 1);
        assert!(out.err.is_empty());
        let envelope = parse_json(&out.out);
        assert_eq!(envelope["schemaVersion"], 1);
        assert_eq!(out.out, format!("{}\n", pyjson::dumps(&envelope)));
        assert!(built().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_root_outside_a_container() {
        let h = Home::new();
        setup(None, vec![]);
        let argv = ["auto", "--once"];
        let out = h.run_with(&argv, |c| {
            c.auto_engine = fake_engine;
            c.is_root = true;
        });
        assert_eq!(out.code, 1);
        assert!(built().is_empty());
    }

    /// The real engine, end to end: every primary account is over its line,
    /// so `auto --once --json` lands on the fallback account and prints the
    /// `switch` event. Readings are adopted with a hold, so no collector
    /// fetches; the sandbox refuses any request off loopback anyway.
    #[test]
    fn once_json_lands_on_the_fallback_when_every_primary_is_over_its_line() {
        let h = Home::new();
        h.fleet(3);
        assert_eq!(h.run(&["fallback", "3"]).code, 0);
        // Account 1 is the live login.
        let claude = h.home().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join(".credentials.json"),
            pyjson::dumps(&json!({"claudeAiOauth": {
                "accessToken": "sk-1", "refreshToken": "rt-1"}})),
        )
        .unwrap();
        std::fs::write(
            h.home().join(".claude.json"),
            pyjson::dumps(&json!({"oauthAccount": {
                "emailAddress": "account-1@example.test", "accountUuid": "uuid-1"}})),
        )
        .unwrap();

        let usage = |pct: f64| json!({"five_hour": {"pct": pct}, "seven_day": {"pct": 0.0}});
        let readings: BTreeMap<String, (Value, f64)> = [
            ("1".to_string(), (usage(96.0), 0.0)),
            ("2".to_string(), (usage(97.0), 0.0)),
            ("3".to_string(), (usage(10.0), 0.0)),
        ]
        .into();
        let identities = (1..=3)
            .map(|n| {
                (
                    n.to_string(),
                    (format!("account-{n}@example.test"), String::new()),
                )
            })
            .collect();
        UsageStore::new(&h.env, &h.backup_root().join("cache"))
            .adopt(&readings, &identities, Some(3600.0))
            .unwrap();

        let out = h.run(&["auto", "--once", "--json"]);
        let events: Vec<Value> = out.out.lines().map(parse_json).collect();
        let switch = events
            .iter()
            .find(|e| e["event"] == "switch")
            .unwrap_or_else(|| panic!("no switch event: {}\n{}", out.out, out.err));
        assert_eq!(out.code, 0, "{}\n{}", out.out, out.err);
        assert_eq!(switch["schemaVersion"], 1);
        assert_eq!(switch["trigger"], "proactive");
        assert_eq!(switch["from"]["number"], 1);
        assert_eq!(switch["to"]["number"], 3);
        assert_eq!(switch["to"]["email"], "account-3@example.test");
        assert_eq!(switch["dryRun"], false);
        assert!(switch["ts"].as_str().unwrap().ends_with('Z'));
        assert_eq!(h.data()["activeAccountNumber"], 3);
    }
}

mod service {
    use super::*;
    use cswap_core::service::{CmdOutput, Runner};
    use std::sync::{Arc, Mutex};

    /// systemctl that always succeeds and reports the unit active.
    #[derive(Default)]
    struct FakeSystemctl {
        calls: Mutex<Vec<String>>,
    }

    impl Runner for FakeSystemctl {
        fn run(&self, program: &str, args: &[&str]) -> Result<CmdOutput, String> {
            let line = format!("{program} {}", args.join(" "));
            self.calls.lock().unwrap().push(line.clone());
            let stdout = if line.contains(" show ") {
                "ActiveState=active\nMainPID=321\n".into()
            } else {
                String::new()
            };
            Ok(CmdOutput {
                code: 0,
                stdout,
                stderr: String::new(),
            })
        }
    }

    fn exe(h: &Home) -> PathBuf {
        let bin = h.home().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("cswap");
        std::fs::write(&exe, b"bin").unwrap();
        exe
    }

    #[test]
    fn status_when_not_installed() {
        let h = Home::new();
        let out = h.run(&["service", "status"]);
        assert_eq!(out.code, 0, "{}", out.err);
        assert!(
            out.out
                .contains("Background service (systemd: cswap-auto.service)")
        );
        assert!(out.out.contains("Not installed"));
        let out = h.run(&["service", "--json"]);
        let j = parse_json(&out.out);
        assert_eq!(j["installed"], false);
        assert_eq!(j["manager"], "systemd");
    }

    #[test]
    fn install_prints_the_pinned_executable_and_status() {
        let h = Home::new();
        let exe = exe(&h);
        let fake = Arc::new(FakeSystemctl::default());
        let f = fake.clone();
        let out = h.run_with(&["service", "install"], |c| {
            c.exe = Some(exe.clone());
            c.service_runner = f;
        });
        assert_eq!(out.code, 0, "{}", out.err);
        assert!(
            out.out.contains(&format!(
                "Background service installed: {} auto --json",
                exe.display()
            )),
            "{}",
            out.out
        );
        assert!(out.out.contains("Running: yes (pid 321)"), "{}", out.out);
        assert!(
            fake.calls
                .lock()
                .unwrap()
                .contains(&"systemctl --user enable cswap-auto.service".to_string())
        );

        let f = fake.clone();
        let out = h.run_with(&["service", "uninstall", "--json"], |c| {
            c.exe = Some(exe.clone());
            c.service_runner = f;
        });
        let j = parse_json(&out.out);
        assert_eq!(j["action"], "uninstall");
        assert_eq!(j["removed"], true);
        assert_eq!(j["status"]["installed"], false);
    }

    #[test]
    fn start_without_install_is_a_handled_error() {
        let h = Home::new();
        let out = h.run(&["service", "start", "--json"]);
        assert_eq!(out.code, 1);
        let j = parse_json(&out.out);
        assert_eq!(j["error"]["type"], "ServiceError");
    }

    #[cfg(unix)]
    #[test]
    fn root_is_refused() {
        let h = Home::new();
        let out = h.run_with(&["service", "install"], |c| c.is_root = true);
        assert_eq!(out.code, 1);
        assert!(out.err.contains("not as root"), "{}", out.err);
    }
}
