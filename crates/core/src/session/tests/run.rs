//! `TestRun`, `TestExec`, `TestShareHistoryDecision`, `TestDefaultLoginSignedOut`,
//! and the no-argument (mapping) launch of `cli._run_launch`.

use std::ffi::OsStr;
use std::sync::Arc;

use serde_json::json;

use super::kit::*;
use crate::credentials::ActiveCredentials;
use crate::session::{Launch, RunOptions, exec_launch};
use crate::{Error, Platform};

fn opts() -> RunOptions {
    RunOptions::default()
}

fn env_has(l: &Launch, key: &str) -> bool {
    l.env.contains_key(OsStr::new(key))
}

fn env_of<'a>(l: &'a Launch, key: &str) -> &'a OsStr {
    &l.env[OsStr::new(key)]
}

#[test]
fn claude_not_on_path() {
    let s = S::with(Platform::MacOs, |e| e.with_var("PATH", "/nonexistent-bin"));
    let err = s.mgr().run("2", &[], opts()).unwrap_err();
    assert!(err.to_string().contains("not found on PATH"), "{err}");
    let err = s.mgr().exec_default(&[]).unwrap_err();
    assert!(err.to_string().contains("not found on PATH"), "{err}");
    assert_eq!(s.launch_count(), 0);
}

#[test]
fn exec_env_and_forwarded_args() {
    let s = S::new();
    let m = s.mgr();
    refresh_rotates(&m);
    let args: Vec<String> = ["--resume", "--model", "x"].map(String::from).to_vec();
    assert_eq!(m.run("2", &args, opts()).unwrap(), 0);
    let l = s.launched();
    assert!(l.program.ends_with("claude"));
    assert_eq!(l.args, args);
    assert_eq!(env_of(&l, "CLAUDE_CONFIG_DIR"), s.session_dir().as_os_str());
    assert!(s.stdout().contains("[session mode]"));
}

#[test]
fn fast_path_for_active_account() {
    let s = S::new();
    s.make_default_login();
    s.mgr().run("2", &[], opts()).unwrap();
    assert!(!env_has(&s.launched(), "CLAUDE_CONFIG_DIR"));
    assert!(s.stdout().contains("already the active default login"));
}

#[test]
fn require_session_refuses_fast_path() {
    let s = S::new();
    s.make_default_login();
    let err = s
        .mgr()
        .run(
            "2",
            &[],
            RunOptions {
                require_session: true,
                ..opts()
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("active default login"), "{err}");
    assert_eq!(s.launch_count(), 0, "nothing may launch");
}

#[test]
fn require_session_is_inert_off_the_active_account() {
    let s = S::new();
    let m = s.mgr();
    refresh_rotates(&m);
    m.run(
        "2",
        &[],
        RunOptions {
            require_session: true,
            ..opts()
        },
    )
    .unwrap();
    assert_eq!(
        env_of(&s.launched(), "CLAUDE_CONFIG_DIR"),
        s.session_dir().as_os_str()
    );
}

#[test]
fn preset_config_dir_still_uses_session_for_other_account() {
    let s = S::with(Platform::MacOs, |e| {
        e.with_var("CLAUDE_CONFIG_DIR", "/somewhere/else")
    });
    write(
        s.home().join(".claude.json"),
        r#"{"oauthAccount": {"emailAddress": "other@example.com"}}"#,
    );
    let m = s.mgr();
    refresh_rotates(&m);
    m.run("2", &[], opts()).unwrap();
    assert_eq!(
        env_of(&s.launched(), "CLAUDE_CONFIG_DIR"),
        s.session_dir().as_os_str()
    );
    assert!(s.stdout().contains("overriding it for this launch"));
}

#[test]
fn preset_config_dir_fast_paths_for_active_default_account() {
    // A session for the active default account would consume the live
    // login's refresh token and log out every claude running on it.
    let s = S::with(Platform::MacOs, |e| {
        e.with_var("CLAUDE_CONFIG_DIR", "/somewhere/else")
    });
    s.make_default_login();
    s.mgr().run("2", &[], opts()).unwrap();
    assert!(!env_has(&s.launched(), "CLAUDE_CONFIG_DIR"));
    assert!(s.stdout().contains("already the active default login"));
}

#[test]
fn preset_config_dir_require_session_refuses_active_default() {
    let s = S::with(Platform::MacOs, |e| {
        e.with_var("CLAUDE_CONFIG_DIR", "/somewhere/else")
    });
    s.make_default_login();
    let err = s
        .mgr()
        .run(
            "2",
            &[],
            RunOptions {
                require_session: true,
                ..opts()
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("active default"), "{err}");
}

#[test]
fn signed_out_default_login_launches_the_session_profile() {
    for preset in [false, true] {
        let s = S::with(Platform::MacOs, |e| {
            if preset {
                e.with_var("CLAUDE_CONFIG_DIR", "/somewhere/else")
            } else {
                e
            }
        });
        // ~/.claude.json still names account 2, but no credential is stored.
        s.make_default_login();
        let m = s.mgr();
        m.hooks.signed_out.set(None);
        refresh_rotates(&m);
        m.run("2", &[], opts()).unwrap();
        assert_eq!(
            env_of(&s.launched(), "CLAUDE_CONFIG_DIR"),
            s.session_dir().as_os_str(),
            "preset={preset}"
        );
        let out = s.stdout();
        assert!(out.contains("holds no usable token"));
        assert!(!out.contains("already the active default login"));
    }
}

#[test]
fn signed_out_default_login_is_not_refused_by_require_session() {
    let s = S::new();
    s.make_default_login();
    let m = s.mgr();
    m.hooks.signed_out.set(None);
    refresh_rotates(&m);
    m.run(
        "2",
        &[],
        RunOptions {
            require_session: true,
            ..opts()
        },
    )
    .unwrap();
    assert!(env_has(&s.launched(), "CLAUDE_CONFIG_DIR"));
}

#[test]
fn working_default_login_keeps_the_fast_path() {
    let s = S::on(Platform::Linux);
    write(s.source().join(".credentials.json"), &creds());
    s.make_default_login();
    let m = s.mgr();
    m.hooks.signed_out.set(None);
    m.run("2", &[], opts()).unwrap();
    assert!(!env_has(&s.launched(), "CLAUDE_CONFIG_DIR"));
    assert!(s.stdout().contains("already the active default login"));
}

#[test]
fn auth_override_vars_scrubbed_from_session_env() {
    let s = S::with(Platform::MacOs, |e| {
        e.with_var("ANTHROPIC_API_KEY", "sk-ant-key")
            .with_var("ANTHROPIC_AUTH_TOKEN", "tok")
            .with_var("UNRELATED_VAR", "kept")
    });
    let m = s.mgr();
    refresh_rotates(&m);
    m.run("2", &[], opts()).unwrap();
    assert!(
        s.stdout()
            .contains("Ignoring ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN")
    );
    let l = s.launched();
    assert!(!env_has(&l, "ANTHROPIC_API_KEY"));
    assert!(!env_has(&l, "ANTHROPIC_AUTH_TOKEN"));
    assert_eq!(env_of(&l, "UNRELATED_VAR"), "kept");
}

#[test]
fn fast_path_keeps_env_untouched() {
    let s = S::with(Platform::MacOs, |e| {
        e.with_var("ANTHROPIC_API_KEY", "sk-ant-key")
    });
    s.make_default_login();
    s.mgr().run("2", &[], opts()).unwrap();
    assert_eq!(env_of(&s.launched(), "ANTHROPIC_API_KEY"), "sk-ant-key");
}

#[test]
fn exec_default_uses_plain_env() {
    let s = S::with(Platform::MacOs, |e| {
        e.with_var("ANTHROPIC_API_KEY", "sk-ant-key")
    });
    s.mgr().exec_default(&["--resume".into()]).unwrap();
    let l = s.launched();
    assert!(l.program.ends_with("claude"));
    assert_eq!(l.args, ["--resume"]);
    assert_eq!(env_of(&l, "ANTHROPIC_API_KEY"), "sk-ant-key");
}

#[test]
fn the_executor_code_is_what_run_returns() {
    let s = S::new();
    s.make_default_login();
    let m = crate::session::SessionManager::new(s.sw()).with_executor(Box::new(|_| Ok(7)));
    m.hooks.signed_out.set(Some(false));
    assert_eq!(m.run("2", &[], opts()).unwrap(), 7);
}

#[cfg(unix)]
#[test]
fn exec_failure_returns_an_error() {
    // The default executor replaces the process; a program that cannot be
    // executed is the one way it returns.
    let err = exec_launch(&Launch {
        program: "/nonexistent/claude".into(),
        args: vec![],
        env: Default::default(),
    })
    .unwrap_err();
    assert!(matches!(err, Error::Io(_)));
}

#[test]
fn unknown_account() {
    let s = S::new();
    assert!(matches!(
        s.mgr().run("9", &[], opts()),
        Err(Error::AccountNotFound(_))
    ));
    assert!(matches!(
        s.mgr().run("nobody@example.com", &[], opts()),
        Err(Error::AccountNotFound(_))
    ));
}

// -- launch(): the mapping-based account choice ------------------------------

#[test]
fn launch_with_an_account_runs_it() {
    let s = S::new();
    s.make_default_login();
    let cwd = s.h.tmp.path().to_path_buf();
    s.mgr().launch(Some("2"), &cwd, &[], opts()).unwrap();
    assert!(s.stdout().contains("Account-2"));
}

#[test]
fn launch_without_an_account_follows_the_mapping() {
    let s = S::new();
    let repo = s.h.tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    crate::mappings::MappingStore::new(s.h.env.clone(), s.backup())
        .set(&repo, ACCOUNT_EMAIL, ORG_UUID)
        .unwrap();
    let m = s.mgr();
    refresh_rotates(&m);
    m.launch(None, &repo.join("sub"), &[], opts()).unwrap();
    assert_eq!(
        env_of(&s.launched(), "CLAUDE_CONFIG_DIR"),
        s.session_dir().as_os_str()
    );
}

#[test]
fn launch_without_a_mapping_runs_plain_claude() {
    let s = S::with(Platform::MacOs, |e| e.with_var("ANTHROPIC_API_KEY", "k"));
    let cwd = s.h.tmp.path().join("elsewhere");
    std::fs::create_dir_all(&cwd).unwrap();
    s.mgr().launch(None, &cwd, &[], opts()).unwrap();
    assert!(s.stdout().contains("No account mapped for"));
    let l = s.launched();
    assert!(!env_has(&l, "CLAUDE_CONFIG_DIR"));
    assert_eq!(env_of(&l, "ANTHROPIC_API_KEY"), "k");
}

#[test]
fn launch_with_a_mapping_to_a_removed_account_warns_and_runs_plain_claude() {
    let s = S::new();
    let repo = s.h.tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    crate::mappings::MappingStore::new(s.h.env.clone(), s.backup())
        .set(&repo, "gone@example.com", "")
        .unwrap();
    s.mgr().launch(None, &repo, &[], opts()).unwrap();
    assert!(
        s.stdout()
            .contains("Mapped account gone@example.com no longer exists")
    );
    assert!(!env_has(&s.launched(), "CLAUDE_CONFIG_DIR"));
}

// -- TestShareHistoryDecision ------------------------------------------------

#[test]
fn shared_unless_turned_off_and_the_flag_wins() {
    let s = S::new();
    let m = s.mgr();
    assert!(m.resolve_share_history(None));
    for stored in [None, Some("true"), Some("false")] {
        if let Some(v) = stored {
            s.turn_sharing(v);
        }
        assert!(m.resolve_share_history(Some(true)));
        assert!(!m.resolve_share_history(Some(false)));
    }
    assert!(!m.resolve_share_history(None));
}

#[test]
fn windows_follows_the_default_the_setting_and_the_flag() {
    let s = S::on(Platform::Windows);
    let m = s.mgr();
    assert!(m.resolve_share_history(None));
    assert!(m.resolve_share_history(Some(true)));
    assert!(!m.resolve_share_history(Some(false)));
    s.turn_sharing("false");
    assert!(!m.resolve_share_history(None));
    assert!(m.resolve_share_history(Some(true)));
    assert_eq!(s.stdout(), "");
}

#[test]
fn run_hands_setup_session_the_request_not_the_answer() {
    for requested in [None, Some(true), Some(false)] {
        let s = S::on(Platform::Windows);
        let m = s.mgr();
        let handed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = handed.clone();
        *m.hooks.setup.borrow_mut() = Some(Arc::new(move |h| {
            seen.lock().unwrap().push(h);
            Err(Error::Session("stop here".into()))
        }));
        let err = m
            .run(
                "2",
                &[],
                RunOptions {
                    share_history: requested,
                    ..opts()
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("stop here"));
        assert_eq!(handed.lock().unwrap().as_slice(), [requested]);
        assert_eq!(s.stdout(), "");
    }
}

#[test]
fn the_flag_is_remembered_as_asked_for() {
    let s = S::new();
    let m = s.mgr();
    m.resolve_share_history(None);
    assert!(!m.share_history_asked.get());
    m.resolve_share_history(Some(true));
    assert!(m.share_history_asked.get());
    m.resolve_share_history(Some(false));
    assert!(!m.share_history_asked.get());
}

#[test]
fn plain_claude_launch_never_asks() {
    let s = S::on(Platform::Windows);
    s.turn_sharing("true");
    s.mgr().exec_default(&[]).unwrap();
    assert_eq!(s.stdout(), "");
}

fn profile_with_its_own_history(s: &S) -> std::path::PathBuf {
    let dir = s.session_dir();
    write(dir.join("projects/-home-user-app/bbb.jsonl"), "profile-b\n");
    dir
}

#[test]
fn fast_path_has_nothing_to_add_when_history_is_shared() {
    let s = S::new();
    s.make_default_login();
    s.mgr().run("2", &[], opts()).unwrap();
    let out = s.stdout();
    assert!(out.contains("already the active default login"));
    assert!(!out.contains("chat history"));
}

#[test]
fn fast_path_says_whose_history_it_uses_when_the_account_has_its_own() {
    for how in ["flag", "setting"] {
        let s = S::new();
        s.make_default_login();
        let dir = profile_with_its_own_history(&s);
        let requested = if how == "setting" {
            s.turn_sharing("false");
            None
        } else {
            Some(false)
        };
        s.mgr()
            .run(
                "2",
                &[],
                RunOptions {
                    share_history: requested,
                    ..opts()
                },
            )
            .unwrap();
        assert!(!env_has(&s.launched(), "CLAUDE_CONFIG_DIR"));
        assert!(s.stdout().contains("default login's chat history"), "{how}");
        assert_eq!(
            read(dir.join("projects/-home-user-app/bbb.jsonl")),
            "profile-b\n"
        );
    }
}

#[test]
fn fast_path_has_nothing_to_add_without_a_history_of_its_own() {
    for how in ["flag", "setting"] {
        let s = S::new();
        s.make_default_login();
        let requested = if how == "setting" {
            s.turn_sharing("false");
            None
        } else {
            Some(false)
        };
        s.mgr()
            .run(
                "2",
                &[],
                RunOptions {
                    share_history: requested,
                    ..opts()
                },
            )
            .unwrap();
        let out = s.stdout();
        assert!(out.contains("already the active default login"));
        assert!(!out.contains("chat history"));
    }
}

#[test]
fn fast_path_merges_on_windows_too() {
    let s = S::on(Platform::Windows);
    s.make_default_login();
    let dir = profile_with_its_own_history(&s);
    s.mgr()
        .run(
            "2",
            &[],
            RunOptions {
                share_history: Some(true),
                ..opts()
            },
        )
        .unwrap();
    assert_eq!(
        read(s.source().join("projects/-home-user-app/bbb.jsonl")),
        "profile-b\n"
    );
    assert!(crate::fsutil::is_link(&dir.join("projects")));
}

// -- TestDefaultLoginSignedOut -----------------------------------------------

fn signed_out_with(s: &S) -> bool {
    let m = s.mgr();
    m.hooks.signed_out.set(None);
    m.default_login_signed_out()
}

#[test]
fn reads_the_default_login() {
    let cases: [(Option<String>, bool); 8] = [
        (None, true),
        (Some(String::new()), true),
        (
            Some(r#"{"claudeAiOauth": {"accessToken": "", "refreshToken": ""}}"#.into()),
            true,
        ),
        (
            Some(r#"{"claudeAiOauth": {"accessToken": "a", "expiresAt": 1}}"#.into()),
            true,
        ),
        (
            Some(r#"{"claudeAiOauth": {"accessToken": "a", "expiresAt": 9999999999999}}"#.into()),
            false,
        ),
        (
            Some(r#"{"claudeAiOauth": {"accessToken": "a"}}"#.into()),
            false,
        ),
        (Some(creds()), false),
        (Some(r#"{"somethingElse": {}}"#.into()), false),
    ];
    for (credential, signed_out) in cases {
        let s = S::on(Platform::Linux);
        if let Some(c) = &credential {
            write(s.source().join(".credentials.json"), c);
        }
        assert_eq!(signed_out_with(&s), signed_out, "{credential:?}");
    }
}

#[test]
fn reads_the_default_profile_not_the_preset_one() {
    let mut preset = std::path::PathBuf::new();
    let s = S::with(Platform::Linux, |e| {
        preset = e.home.parent().unwrap().join("preset-profile");
        e.with_var("CLAUDE_CONFIG_DIR", preset.as_os_str())
    });
    write(preset.join(".credentials.json"), &creds());
    assert!(signed_out_with(&s));
    assert_eq!(s.h.env.var("CLAUDE_CONFIG_DIR"), Some(preset.as_os_str()));
}

#[test]
fn an_unreadable_keychain_keeps_the_fast_path() {
    let s = S::new();
    s.h.active_reads(ActiveCredentials {
        value: None,
        keychain_unavailable: true,
        degraded: true,
    });
    assert!(!signed_out_with(&s));
}

#[test]
fn a_redirected_credential_store_keeps_the_fast_path() {
    let mut redirected = std::path::PathBuf::new();
    let s = S::with(Platform::Linux, |e| {
        redirected = e.home.parent().unwrap().join("redirected-store");
        e.with_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", redirected.as_os_str())
    });
    write(redirected.join(".credentials.json"), &creds());
    assert!(!signed_out_with(&s));
}

#[test]
fn an_empty_override_still_reads_the_default_store() {
    let s = S::with(Platform::Linux, |e| {
        e.with_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", "")
    });
    assert!(signed_out_with(&s));
}

#[test]
fn identity_of_the_default_login() {
    let s = S::new();
    let m = s.mgr();
    assert_eq!(m.default_login_identity(), None);
    write(
        s.home().join(".claude.json"),
        &crate::pyjson::dumps(
            &json!({"oauthAccount": {"emailAddress": "a@x", "organizationUuid": null}}),
        ),
    );
    assert_eq!(m.default_login_identity(), Some(("a@x".into(), "".into())));
}
