//! `TestMcpMirror`.

use std::path::PathBuf;

use serde_json::{Value, json};

use super::kit::*;
use crate::Platform;
use crate::pyjson::dumps;
use crate::session::{MCP_DISPLACED_STASH, MCP_MIRROR_MARKER};

fn github() -> Value {
    json!({"type": "stdio", "command": "gh-mcp", "env": {"TOKEN": "abc"}})
}

fn local() -> Value {
    json!({"type": "stdio", "command": "mine"})
}

/// `mcp_setup`: a default config with user and project servers, and a
/// profile with its own config.
fn mcp_setup() -> (S, PathBuf, PathBuf) {
    let s = S::on(Platform::MacOs);
    let default_config = s.home().join(".claude.json");
    write(
        &default_config,
        &dumps(&json!({
            "oauthAccount": {"emailAddress": "default@example.com"},
            "mcpServers": {"github": github()},
            "projects": {"/repo": {"mcpServers": {"proj-local": {}}}},
        })),
    );
    let dir = s.session_dir();
    write(
        dir.join(".claude.json"),
        &dumps(&json!({
            "oauthAccount": {"emailAddress": ACCOUNT_EMAIL},
            "theme": "light",
            "projects": {"/w": {"allowedTools": []}},
        })),
    );
    (s, default_config, dir)
}

fn session_config(dir: &std::path::Path) -> Value {
    json_of(dir.join(".claude.json"))
}

fn set_session_mcp(dir: &std::path::Path, servers: Value) {
    let mut config = session_config(dir);
    config["mcpServers"] = servers;
    write(dir.join(".claude.json"), &dumps(&config));
}

fn set_default_mcp(default_config: &std::path::Path, servers: Option<Value>) {
    let mut data = json_of(default_config);
    match servers {
        None => {
            data.as_object_mut().unwrap().remove("mcpServers");
        }
        Some(v) => data["mcpServers"] = v,
    }
    write(default_config, &dumps(&data));
}

#[cfg(unix)]
#[test]
fn bootstrap_launch_mirrors() {
    let s = S::new();
    write(
        s.home().join(".claude.json"),
        &dumps(&json!({"mcpServers": {"github": github()}})),
    );
    let m = s.mgr();
    refresh_rotates(&m);
    let (dir, _, _) = m.setup_session("2", true, None).unwrap();
    let config = session_config(&dir);
    assert_eq!(config["mcpServers"], json!({"github": github()}));
    assert_eq!(config["oauthAccount"]["emailAddress"], ACCOUNT_EMAIL);
    assert!(dir.join(MCP_MIRROR_MARKER).exists());
    assert!(!dir.join(MCP_DISPLACED_STASH).exists());
}

#[test]
fn mirror_preserves_other_keys() {
    let (s, _, dir) = mcp_setup();
    s.mgr().sync_sharing(&dir, true, false);
    let config = session_config(&dir);
    assert_eq!(config["mcpServers"], json!({"github": github()}));
    assert_eq!(config["oauthAccount"]["emailAddress"], ACCOUNT_EMAIL);
    assert_eq!(config["theme"], "light");
    assert_eq!(config["projects"], json!({"/w": {"allowedTools": []}}));
}

#[test]
fn edit_and_delete_propagate() {
    let (s, default_config, dir) = mcp_setup();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    let mut gh = github();
    gh["env"] = json!({"TOKEN": "rotated"});
    let edited = json!({"github": gh, "new": {}});
    set_default_mcp(&default_config, Some(edited.clone()));
    m.sync_sharing(&dir, true, false);
    assert_eq!(session_config(&dir)["mcpServers"], edited);
    set_default_mcp(&default_config, Some(json!({"new": {}})));
    m.sync_sharing(&dir, true, false);
    assert_eq!(session_config(&dir)["mcpServers"], json!({"new": {}}));
}

#[test]
fn default_without_key_removes_key() {
    let (s, default_config, dir) = mcp_setup();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    set_default_mcp(&default_config, None);
    m.sync_sharing(&dir, true, false);
    assert!(session_config(&dir).get("mcpServers").is_none());
}

#[test]
fn legacy_config_json_source() {
    let (s, _, dir) = mcp_setup();
    write(
        s.source().join(".config.json"),
        &dumps(&json!({"mcpServers": {"legacy-src": {}}})),
    );
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"legacy-src": {}})
    );
}

#[test]
fn session_local_change_reset_without_stash() {
    let (s, _, dir) = mcp_setup();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false); // adopt
    let mut config = session_config(&dir);
    config["mcpServers"]["mine"] = local();
    write(dir.join(".claude.json"), &dumps(&config));
    m.sync_sharing(&dir, true, false);
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"github": github()})
    );
    assert!(!dir.join(MCP_DISPLACED_STASH).exists());
}

#[test]
fn migration_stashes_displaced_only() {
    let (s, _, dir) = mcp_setup();
    set_session_mcp(&dir, json!({"pre-feature": local(), "github": github()}));
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"github": github()})
    );
    assert_eq!(
        json_of(dir.join(MCP_DISPLACED_STASH)),
        json!({"schemaVersion": 1, "mcpServers": {"pre-feature": local()}})
    );
    assert!(s.stdout().contains("saved to"));
    assert!(dir.join(MCP_MIRROR_MARKER).exists());
}

#[test]
fn stash_is_write_once() {
    let (s, _, dir) = mcp_setup();
    let original = json!({"schemaVersion": 1, "mcpServers": {"real-pre-feature": {}}});
    write(dir.join(MCP_DISPLACED_STASH), &dumps(&original));
    set_session_mcp(&dir, json!({"drift": {}}));
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"github": github()})
    );
    assert_eq!(json_of(dir.join(MCP_DISPLACED_STASH)), original);
}

#[test]
fn invalid_stash_blocks_reset() {
    let (s, _, dir) = mcp_setup();
    std::fs::create_dir(dir.join(MCP_DISPLACED_STASH)).unwrap();
    set_session_mcp(&dir, json!({"pre-feature": local()}));
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"pre-feature": local()})
    );
    assert!(!dir.join(MCP_MIRROR_MARKER).exists());
}

#[test]
fn null_valued_entry_is_stashed() {
    let (s, _, dir) = mcp_setup();
    set_session_mcp(&dir, json!({"weird": null, "github": github()}));
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(
        json_of(dir.join(MCP_DISPLACED_STASH))["mcpServers"],
        json!({"weird": null})
    );
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"github": github()})
    );
}

#[test]
fn stash_failure_aborts_reset() {
    let (s, _, dir) = mcp_setup();
    set_session_mcp(&dir, json!({"pre-feature": local()}));
    let m = s.mgr();
    fail_at(&m, |p| match p {
        Point::WriteJson { path } if path.ends_with(MCP_DISPLACED_STASH) => {
            Err(denied("disk full"))
        }
        _ => Ok(()),
    });
    m.sync_sharing(&dir, true, false);
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"pre-feature": local()})
    );
    assert!(!dir.join(MCP_MIRROR_MARKER).exists());
}

#[test]
fn in_sync_first_run_adopts_without_write() {
    let (s, _, dir) = mcp_setup();
    set_session_mcp(&dir, json!({"github": github()}));
    let before = std::fs::read(dir.join(".claude.json")).unwrap();
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(std::fs::read(dir.join(".claude.json")).unwrap(), before);
    assert!(!dir.join(".claude.json.lock").exists(), "released");
    assert!(dir.join(MCP_MIRROR_MARKER).exists());
}

#[test]
fn adopted_in_sync_run_takes_no_lock() {
    let (s, _, dir) = mcp_setup();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    fail_at(&m, |p| match p {
        Point::ProperLock => panic!("lock taken on the adopted in-sync path"),
        _ => Ok(()),
    });
    m.sync_sharing(&dir, true, false);
}

#[test]
fn fail_open_on_bad_source() {
    for state in [
        "missing",
        "corrupt",
        "non_dict_root",
        "non_dict_key",
        "binary",
    ] {
        let (s, default_config, dir) = mcp_setup();
        match state {
            "missing" => std::fs::remove_file(&default_config).unwrap(),
            "corrupt" => write(&default_config, "{not json"),
            "non_dict_root" => write(&default_config, "[]"),
            "non_dict_key" => write(&default_config, r#"{"mcpServers": ["bad"]}"#),
            _ => std::fs::write(&default_config, b"\xff\xfe not utf-8 \x00").unwrap(),
        }
        let before = std::fs::read(dir.join(".claude.json")).unwrap();
        s.mgr().sync_sharing(&dir, true, false);
        assert_eq!(
            std::fs::read(dir.join(".claude.json")).unwrap(),
            before,
            "{state}"
        );
        assert!(!dir.join(MCP_MIRROR_MARKER).exists(), "{state}");
    }
}

#[test]
fn fail_open_on_bad_target_mcp() {
    for bad in [json!(null), json!([]), json!("a-string")] {
        let (s, _, dir) = mcp_setup();
        set_session_mcp(&dir, bad.clone());
        let before = std::fs::read(dir.join(".claude.json")).unwrap();
        s.mgr().sync_sharing(&dir, true, false);
        assert_eq!(
            std::fs::read(dir.join(".claude.json")).unwrap(),
            before,
            "{bad}"
        );
        assert!(!dir.join(MCP_MIRROR_MARKER).exists());
    }
}

#[test]
fn corrupt_session_config_skipped() {
    let (s, _, dir) = mcp_setup();
    write(dir.join(".claude.json"), "{broken");
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(read(dir.join(".claude.json")), "{broken");
    assert!(!dir.join(MCP_MIRROR_MARKER).exists());
}

#[cfg(unix)]
#[test]
fn symlinked_session_config_skipped() {
    let (s, _, dir) = mcp_setup();
    let elsewhere = s.home().join("elsewhere.json");
    std::fs::rename(dir.join(".claude.json"), &elsewhere).unwrap();
    symlink(&elsewhere, dir.join(".claude.json"));
    let before = std::fs::read(&elsewhere).unwrap();
    s.mgr().sync_sharing(&dir, true, false);
    assert!(dir.join(".claude.json").is_symlink());
    assert_eq!(std::fs::read(&elsewhere).unwrap(), before);
}

#[test]
fn held_lock_fails_open() {
    let (s, _, dir) = mcp_setup();
    std::fs::create_dir(dir.join(".claude.json.lock")).unwrap(); // a live holder
    let before = std::fs::read(dir.join(".claude.json")).unwrap();
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(std::fs::read(dir.join(".claude.json")).unwrap(), before);
}

#[test]
fn no_share_before_adoption_untouched() {
    let (s, _, dir) = mcp_setup();
    set_session_mcp(&dir, json!({"pre-feature": local()}));
    s.mgr().sync_sharing(&dir, false, false);
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"pre-feature": local()})
    );
}

#[test]
fn no_share_after_adoption_removes_then_restores() {
    let (s, _, dir) = mcp_setup();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    m.sync_sharing(&dir, false, false);
    let config = session_config(&dir);
    assert!(config.get("mcpServers").is_none());
    assert_eq!(config["oauthAccount"]["emailAddress"], ACCOUNT_EMAIL);
    assert!(dir.join(MCP_MIRROR_MARKER).exists(), "adoption is history");
    m.sync_sharing(&dir, true, false);
    assert_eq!(
        session_config(&dir)["mcpServers"],
        json!({"github": github()})
    );
}

#[test]
fn removing_the_key_keeps_the_other_keys_in_order() {
    let (s, default_config, dir) = mcp_setup();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    set_default_mcp(&default_config, None);
    m.sync_sharing(&dir, true, false);
    let keys: Vec<String> = session_config(&dir)
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, ["oauthAccount", "theme", "projects"]);
}
