//! The module-level profile helpers.
use crate::credentials::services::keychain_service_name;
use crate::macos_keychain::keychain_account_name;
use crate::session::*;
use crate::{Env, Platform};
use std::path::Path;

#[test]
fn slug_replaces_unsafe_characters() {
    assert_eq!(slugify_email("user+x@ex.com"), "user_x_ex.com");
    assert_eq!(slugify_email("a/b\\c:d"), "a_b_c_d");
    assert_eq!(slugify_email("ü@x.io"), "__x.io");
}

#[test]
fn session_dir_is_slot_prefixed() {
    let p = session_dir_for(Path::new("/b"), "2", "user@x.com");
    assert_eq!(p, Path::new("/b/sessions/2-user_x.com"));
}

#[test]
fn stale_marker_is_a_sibling_and_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux);
    let dir = tmp.path().join("sessions").join("1-a");
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(
        stale_marker_for(&dir),
        tmp.path()
            .join("sessions")
            .join(format!(".1-a{STALE_MARKER}"))
    );
    assert!(!is_session_stale(&dir));
    assert!(mark_session_stale(&env, &dir));
    assert!(is_session_stale(&dir));
    assert!(clear_session_stale(&env, &dir));
    assert!(!is_session_stale(&dir));
    // The legacy child location is honoured and cleared too.
    std::fs::write(dir.join(STALE_MARKER), "").unwrap();
    assert!(is_session_stale(&dir));
    assert!(clear_session_stale(&env, &dir));
    assert!(!is_session_stale(&dir));
}

#[test]
fn identity_reads_and_drift() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert_eq!(read_session_identity(dir), None);
    assert!(!session_identity_drifted(dir, "a@x", ""));
    std::fs::write(
        dir.join(".claude.json"),
        r#"{"oauthAccount": {"emailAddress": "a@x", "organizationUuid": "o1"}}"#,
    )
    .unwrap();
    assert_eq!(
        read_session_identity(dir),
        Some(("a@x".into(), "o1".into()))
    );
    assert!(!session_identity_drifted(dir, "a@x", "o1"));
    assert!(!session_identity_drifted(dir, "a@x", ""));
    assert!(session_identity_drifted(dir, "a@x", "o2"));
    assert!(session_identity_drifted(dir, "b@x", "o1"));
    std::fs::write(dir.join(".claude.json"), "not json{{{").unwrap();
    assert_eq!(read_session_identity(dir), None);
}

#[test]
fn config_dir_read_prefers_the_keychain_on_macos() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::MacOs);
    let dir = tmp.path().join("p");
    std::fs::create_dir_all(&dir).unwrap();
    let raw = dir.to_string_lossy().into_owned();
    assert_eq!(
        read_config_dir_credentials(&env, &raw, true, None).unwrap(),
        None
    );
    std::fs::write(dir.join(".credentials.json"), "seed").unwrap();
    assert_eq!(
        read_session_credentials(&env, &dir).as_deref(),
        Some("seed")
    );
    env.keychain
        .set(
            &keychain_service_name(&raw),
            &keychain_account_name(&env),
            "rotated",
        )
        .unwrap();
    assert_eq!(
        read_session_credentials(&env, &dir).as_deref(),
        Some("rotated")
    );
    assert!(delete_macos_keychain_entry(&env, &dir));
    assert_eq!(
        read_session_credentials(&env, &dir).as_deref(),
        Some("seed")
    );
}

// -- TestHelpers -------------------------------------------------------------

#[test]
fn slugify_plain_plus_unicode_and_windows_illegal() {
    assert_eq!(slugify_email("user@example.com"), "user_example.com");
    assert_eq!(
        slugify_email("user+tag@example.com"),
        "user_tag_example.com"
    );
    let slug = slugify_email("bø@x.com");
    assert_eq!(slug, "b__x.com");
    assert!(slug.is_ascii());
    let slug = slugify_email("a<>:\"/\\|?*b@x.com");
    assert!(!slug.chars().any(|c| "<>:\"/\\|?*".contains(c)));
}

#[test]
fn keychain_service_name_nfc_and_nfd_are_equal() {
    use unicode_normalization::UnicodeNormalization;
    let nfc: String = "/tmp/sé".nfc().collect();
    let nfd: String = "/tmp/sé".nfd().collect();
    assert_ne!(nfc, nfd);
    assert_eq!(keychain_service_name(&nfc), keychain_service_name(&nfd));
}

#[test]
fn probe_env_drops_auth_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux)
        .with_var("ANTHROPIC_API_KEY", "sk-key")
        .with_var("CLAUDE_CODE_OAUTH_TOKEN", "sk-tok")
        .with_var("KEEP", "yes");
    let vars = probe_env(&env, tmp.path());
    assert!(!vars.contains_key(std::ffi::OsStr::new("ANTHROPIC_API_KEY")));
    assert!(!vars.contains_key(std::ffi::OsStr::new("CLAUDE_CODE_OAUTH_TOKEN")));
    assert_eq!(vars[std::ffi::OsStr::new("KEEP")], "yes");
    assert_eq!(
        vars[std::ffi::OsStr::new("CLAUDE_CONFIG_DIR")],
        tmp.path().as_os_str()
    );
}

#[test]
fn scan_live_sessions_missing_dead_own_and_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux);
    let dir = tmp.path().join("p");
    assert_eq!(scan_live_sessions(&env, &dir.join("nope")), (vec![], 0));

    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    let dead = (1_i64 << 22) + 12345;
    std::fs::write(
        dir.join("sessions").join(format!("{dead}.json")),
        format!("{{\"pid\": {dead}}}"),
    )
    .unwrap();
    assert_eq!(scan_live_sessions(&env, &dir), (vec![], 0));
    assert!(profile_is_quiescent(&env, &dir), "a dead pid is quiescent");

    super::kit::make_live(&dir);
    let (sessions, unreadable) = scan_live_sessions(&env, &dir);
    assert_eq!(
        sessions.iter().map(|s| s.pid).collect::<Vec<_>>(),
        vec![i64::from(std::process::id())]
    );
    assert_eq!(unreadable, 0);

    let other = tmp.path().join("q");
    std::fs::create_dir_all(other.join("sessions")).unwrap();
    std::fs::write(other.join("sessions").join("9999.json"), "not json{{{").unwrap();
    assert_eq!(scan_live_sessions(&env, &other), (vec![], 1));
    assert!(
        !profile_is_quiescent(&env, &other),
        "an unreadable record is not evidence that nothing runs"
    );
}

// -- TestSessionIdentity -----------------------------------------------------

fn write_identity(dir: &Path, email: &str, org: Option<&str>) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join(".claude.json"),
        crate::pyjson::dumps(
            &serde_json::json!({"oauthAccount": {"emailAddress": email, "organizationUuid": org}}),
        ),
    )
    .unwrap();
}

#[test]
fn identity_variants() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_identity(dir, "a@x.com", None);
    assert_eq!(
        read_session_identity(dir),
        Some(("a@x.com".into(), "".into()))
    );
    assert!(
        !session_identity_drifted(dir, "a@x.com", "org-A"),
        "lenient on an empty side"
    );
    write_identity(dir, "a@x.com", Some("org-B"));
    assert!(!session_identity_drifted(dir, "a@x.com", ""));
    assert!(session_identity_drifted(dir, "a@x.com", "org-A"));
    std::fs::write(dir.join(".claude.json"), b"\xff\xfe{}").unwrap();
    assert_eq!(read_session_identity(dir), None);
    assert!(!session_identity_drifted(dir, "a@x.com", "org-A"));
    std::fs::write(dir.join(".claude.json"), r#"{"oauthAccount": {}}"#).unwrap();
    assert_eq!(read_session_identity(dir), None);
    assert_eq!(read_session_identity(&dir.join("nope")), None);
}

// -- TestSurvivorSelection ---------------------------------------------------

fn lines_file(path: &Path, lines: &[&str]) -> std::path::PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(path, text).unwrap();
    path.to_path_buf()
}

#[test]
fn last_timestamp_scans_back_and_skips_junk() {
    let tmp = tempfile::tempdir().unwrap();
    let f = lines_file(
        &tmp.path().join("a.jsonl"),
        &[
            r#"{"type": "user", "timestamp": "2026-07-22T01:33:08.788Z"}"#,
            r#"{"type": "last-prompt", "prompt": "hi"}"#,
        ],
    );
    assert_eq!(
        last_timestamp(&f).as_deref(),
        Some("2026-07-22T01:33:08.788Z")
    );
    let f = lines_file(&tmp.path().join("b.jsonl"), &[r#"{"type": "last-prompt"}"#]);
    assert_eq!(last_timestamp(&f), None);
    let f = lines_file(
        &tmp.path().join("c.jsonl"),
        &[
            r#"{"timestamp": "2026-07-01T00:00:00.000Z"}"#,
            "not json at all",
        ],
    );
    assert_eq!(
        last_timestamp(&f).as_deref(),
        Some("2026-07-01T00:00:00.000Z")
    );
}

#[test]
fn survivor_selection_order() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let five = [r#"{"timestamp": "2026-07-21T20:39:55.399Z"}"#; 5];
    let target = lines_file(&t.join("1/t.jsonl"), &five);
    let cand = lines_file(
        &t.join("1/c.jsonl"),
        &[r#"{"timestamp": "2026-07-23T18:03:53.827Z"}"#],
    );
    assert!(profile_copy_wins(&target, &cand), "shorter but newer wins");

    let target = lines_file(
        &t.join("2/t.jsonl"),
        &[r#"{"timestamp": "2026-07-23T18:03:53.827Z"}"#],
    );
    let many = [r#"{"timestamp": "2026-07-21T20:39:55.399Z"}"#; 99];
    let cand = lines_file(&t.join("2/c.jsonl"), &many);
    assert!(!profile_copy_wins(&target, &cand), "earlier loses");

    let target = lines_file(
        &t.join("3/t.jsonl"),
        &[r#"{"timestamp": "2026-07-01T00:00:00.000Z"}"#],
    );
    let cand = lines_file(&t.join("3/c.jsonl"), &[r#"{"type": "mode"}"#; 50]);
    assert!(!profile_copy_wins(&target, &cand), "untimestamped loses");

    let target = lines_file(&t.join("4/t.jsonl"), &["# a"]);
    let cand = lines_file(&t.join("4/c.jsonl"), &["# a", "# b"]);
    assert!(profile_copy_wins(&target, &cand), "line count breaks a tie");

    let same = [r#"{"timestamp": "2026-07-01T00:00:00.000Z"}"#];
    let target = lines_file(&t.join("5/t.jsonl"), &same);
    let cand = lines_file(&t.join("5/c.jsonl"), &same);
    assert!(
        !profile_copy_wins(&target, &cand),
        "an exact tie keeps the target"
    );
}

#[test]
fn split_lines_matches_python() {
    assert_eq!(split_lines("a\nb\r\nc\rd"), vec!["a", "b", "c", "d"]);
    assert_eq!(split_lines("a\n"), vec!["a"]);
    assert_eq!(split_lines("a\n\nb"), vec!["a", "", "b"]);
    assert_eq!(split_lines("x\u{2028}y"), vec!["x", "y"]);
    assert!(split_lines("").is_empty());
}

#[test]
fn adds_nothing_only_for_a_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    std::fs::write(t.join("shared"), "a\nb\nc\n").unwrap();
    std::fs::write(t.join("same"), "a\nb\nc\n").unwrap();
    std::fs::write(t.join("prefix"), "a\nb\n").unwrap();
    std::fs::write(t.join("longer"), "a\nb\nc\nd\n").unwrap();
    std::fs::write(t.join("diff"), "x\n").unwrap();
    assert!(adds_nothing(&t.join("shared"), &t.join("same")));
    assert!(adds_nothing(&t.join("shared"), &t.join("prefix")));
    assert!(!adds_nothing(&t.join("shared"), &t.join("longer")));
    assert!(!adds_nothing(&t.join("shared"), &t.join("diff")));
    assert!(!adds_nothing(&t.join("shared"), &t.join("missing")));
}

// -- TestHistoryMergeNeverLooksThroughLinks::test_history_tree_... ----------

#[cfg(unix)]
#[test]
fn history_tree_is_deepest_first_and_names_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    std::fs::write(root.join("a/b/f.jsonl"), "x").unwrap();
    std::fs::write(root.join("c.jsonl"), "y").unwrap();

    let tree = history_tree(&root).unwrap();
    let mut set = tree.clone();
    set.sort();
    let mut want = vec![
        root.join("a"),
        root.join("a/b"),
        root.join("a/b/f.jsonl"),
        root.join("c.jsonl"),
    ];
    want.sort();
    assert_eq!(set, want);
    let index = |p: &Path| tree.iter().position(|x| x == p).unwrap();
    assert!(index(&root.join("a/b/f.jsonl")) < index(&root.join("a/b")));
    assert!(index(&root.join("a/b")) < index(&root.join("a")));

    std::os::unix::fs::symlink(tmp.path(), root.join("a/up")).unwrap();
    let err = history_tree(&root).unwrap_err();
    assert!(err.to_string().contains("is a link"));
}

#[test]
fn mkdir_private_sets_0700_on_every_level() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux);
    let deep = tmp.path().join("x/y/z");
    mkdir_private(&env, &deep).unwrap();
    assert!(deep.is_dir());
    #[cfg(unix)]
    for p in [tmp.path().join("x"), tmp.path().join("x/y"), deep.clone()] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(p).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    mkdir_private(&env, &deep).unwrap(); // idempotent
}
