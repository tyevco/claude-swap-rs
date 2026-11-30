//! `TestShareHistoryWindows` and `TestShareHistoryWindowsSymlinks`: the
//! Windows platform on any host (a symlink stands in for the junction).

use std::path::PathBuf;

use super::kit::*;
use crate::Platform;
use crate::fsutil::{is_link, link_points_at, make_dir_link};
use crate::session::{RunOptions, SHARE_MANIFEST};

fn win_history(symlinks: bool) -> (S, PathBuf, PathBuf) {
    let s = S::on(Platform::Windows);
    let source = s.source();
    write(source.join("settings.json"), "{}");
    write(source.join("CLAUDE.md"), "# memory");
    write(source.join("skills/a.md"), "skill");
    write(source.join("projects/-home-user-app/aaa.jsonl"), "main-a\n");
    write(source.join("history.jsonl"), "{\"p\": \"main\"}\n");
    let dir = s.session_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let _ = symlinks;
    (s, source, dir)
}

fn mgr(s: &S, symlinks: bool) -> crate::session::SessionManager<'_> {
    let m = s.mgr();
    m.hooks.can_symlink.set(Some(symlinks));
    m
}

fn no_staging_left(dir: &std::path::Path, item: &str) -> bool {
    std::fs::read_dir(dir).unwrap().flatten().all(|e| {
        !e.file_name()
            .to_string_lossy()
            .starts_with(&format!("{item}."))
    })
}

fn own(dir: &std::path::Path) -> PathBuf {
    let own = dir.join("projects/-home-user-app");
    write(own.join("bbb.jsonl"), "profile-b\n");
    own
}

#[test]
fn projects_are_shared_and_the_history_file_is_not() {
    let (s, source, dir) = win_history(false);
    mgr(&s, false).sync_sharing(&dir, true, true);
    assert!(is_link(&dir.join("projects")));
    assert!(link_points_at(
        &dir.join("projects"),
        &source.join("projects")
    ));
    assert_eq!(
        read(dir.join("projects/-home-user-app/aaa.jsonl")),
        "main-a\n"
    );
    assert!(!dir.join("history.jsonl").exists());
    let items = manifest_items(&dir);
    assert!(items.contains(&"projects".into()));
    assert!(!items.contains(&"history.jsonl".into()));
    let out = s.stdout();
    assert!(out.contains("history.jsonl stays per-account"));
    assert!(out.contains("Developer Mode"));
}

#[test]
fn said_once_per_launch() {
    let (s, _, dir) = win_history(false);
    let m = mgr(&s, false);
    m.sync_sharing(&dir, true, true);
    assert_eq!(s.stdout().matches("stays per-account").count(), 1);
    m.sync_sharing(&dir, true, true);
    assert_eq!(s.stdout().matches("stays per-account").count(), 1);
}

fn warned_unlinkable(m: &crate::session::SessionManager<'_>) -> bool {
    m.hooks
        .warned
        .borrow()
        .iter()
        .any(|w| w.contains("history.jsonl stays per-account"))
}

#[test]
fn dimmed_for_the_default_a_warning_when_asked_for() {
    let (s, _, dir) = win_history(false);
    let m = mgr(&s, false);
    m.resolve_share_history(None);
    m.sync_sharing(&dir, true, true);
    assert!(!warned_unlinkable(&m));
    m.resolve_share_history(Some(true));
    m.sync_sharing(&dir, true, true);
    assert!(warned_unlinkable(&m));
}

#[test]
fn a_warning_when_the_setting_asks_for_it() {
    let (s, _, dir) = win_history(false);
    s.turn_sharing("true");
    let m = mgr(&s, false);
    m.resolve_share_history(None);
    m.sync_sharing(&dir, true, true);
    assert!(warned_unlinkable(&m));
}

#[test]
fn a_launch_says_it_as_loudly_as_it_asked() {
    for requested in [None, Some(true)] {
        let (s, _, _) = win_history(false);
        let m = mgr(&s, false);
        refresh_rotates(&m);
        m.run(
            "2",
            &[],
            RunOptions {
                share_history: requested,
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert!(s.stdout().contains("history.jsonl stays per-account"));
        assert_eq!(
            warned_unlinkable(&m),
            requested == Some(true),
            "{requested:?}"
        );
    }
}

#[test]
fn the_accounts_own_history_file_is_kept_not_merged() {
    let (s, source, dir) = win_history(false);
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
    mgr(&s, false).sync_sharing(&dir, true, true);
    assert_eq!(read(dir.join("history.jsonl")), "{\"p\": \"profile\"}\n");
    assert_eq!(read(source.join("history.jsonl")), "{\"p\": \"main\"}\n");
    assert!(is_link(&dir.join("projects")));
}

#[test]
fn own_transcripts_are_merged_then_linked() {
    let (s, source, dir) = win_history(false);
    own(&dir);
    mgr(&s, false).sync_sharing(&dir, true, true);
    assert!(is_link(&dir.join("projects")));
    let merged = source.join("projects/-home-user-app");
    assert_eq!(read(merged.join("bbb.jsonl")), "profile-b\n");
    assert_eq!(read(merged.join("aaa.jsonl")), "main-a\n");
}

#[test]
fn a_history_link_made_with_the_privilege_keeps_working() {
    let (s, source, dir) = win_history(false);
    symlink(source.join("history.jsonl"), dir.join("history.jsonl"));
    mgr(&s, false).sync_sharing(&dir, true, true);
    assert!(dir.join("history.jsonl").is_symlink());
    assert!(manifest_items(&dir).contains(&"history.jsonl".into()));
    assert!(!s.stdout().contains("stays per-account"));
}

#[test]
fn toggle_off_removes_the_link_and_keeps_the_data() {
    let (s, source, dir) = win_history(false);
    let m = mgr(&s, false);
    m.sync_sharing(&dir, true, true);
    m.sync_sharing(&dir, true, false);
    assert!(!dir.join("projects").exists());
    assert!(!is_link(&dir.join("projects")));
    assert_eq!(
        read(source.join("projects/-home-user-app/aaa.jsonl")),
        "main-a\n"
    );
}

#[test]
fn a_stale_manifest_never_deletes_real_history() {
    let (s, _, dir) = win_history(false);
    let own = own(&dir);
    write(
        dir.join(SHARE_MANIFEST),
        r#"{"items": ["projects"], "mode": "copy"}"#,
    );
    mgr(&s, false).sync_sharing(&dir, true, false);
    assert_eq!(read(own.join("bbb.jsonl")), "profile-b\n");
}

#[test]
fn no_directory_link_possible_keeps_transcripts_apart_and_says_so() {
    let (s, source, dir) = win_history(false);
    let own = own(&dir);
    let m = mgr(&s, false);
    m.hooks.can_junction.set(Some(false));
    m.sync_sharing(&dir, true, true);
    assert_eq!(read(own.join("bbb.jsonl")), "profile-b\n");
    assert!(!source.join("projects/-home-user-app/bbb.jsonl").exists());
    let out = s.stdout();
    assert!(out.contains("projects stays per-account"));
    assert!(out.contains("junction"));
}

#[test]
fn a_directory_link_that_cannot_be_made_leaves_transcripts_where_they_were() {
    let (s, source, dir) = win_history(false);
    let own = own(&dir);
    let m = mgr(&s, false);
    fail_at(&m, |p| match p {
        Point::MakeDirLink { .. } => Err(denied("The request is not supported")),
        _ => Ok(()),
    });
    m.sync_sharing(&dir, true, true);
    assert_eq!(read(own.join("bbb.jsonl")), "profile-b\n");
    assert!(!is_link(&dir.join("projects")));
    assert!(!source.join("projects/-home-user-app/bbb.jsonl").exists());
    assert!(no_staging_left(&dir, "projects"));
    assert!(s.stdout().contains("projects: it could not be linked here"));
}

#[test]
fn staging_links_left_by_an_interrupted_launch_are_cleared() {
    // With history still in the profile.
    let (s, source, dir) = win_history(false);
    own(&dir);
    make_dir_link(&source, &dir.join("projects.cswap-link-staging")).unwrap();
    mgr(&s, false).sync_sharing(&dir, true, true);
    assert!(is_link(&dir.join("projects")));
    assert_eq!(
        read(source.join("projects/-home-user-app/bbb.jsonl")),
        "profile-b\n"
    );
    assert!(no_staging_left(&dir, "projects"));

    // With the history already gone.
    let (s, source, dir) = win_history(false);
    make_dir_link(
        &source.join("projects"),
        &dir.join("projects.cswap-link-staging"),
    )
    .unwrap();
    mgr(&s, false).sync_sharing(&dir, true, true);
    assert!(is_link(&dir.join("projects")));
    assert!(no_staging_left(&dir, "projects"));

    // By a launch that does not share history.
    let (s, source, dir) = win_history(false);
    make_dir_link(
        &source.join("projects"),
        &dir.join("projects.cswap-link-staging"),
    )
    .unwrap();
    mgr(&s, false).sync_sharing(&dir, true, false);
    assert!(no_staging_left(&dir, "projects"));
    assert!(source.join("projects/-home-user-app/aaa.jsonl").exists());
}

#[test]
fn only_a_link_is_cleared_from_the_staging_name() {
    let (s, _, dir) = win_history(false);
    let odd = dir.join("projects.cswap-link-staging");
    write(odd.join("keep.jsonl"), "not a link\n");
    mgr(&s, false).sync_sharing(&dir, true, true);
    assert_eq!(read(odd.join("keep.jsonl")), "not a link\n");
    assert!(is_link(&dir.join("projects")));
}

#[test]
fn a_staging_link_is_left_while_a_peer_holds_the_lock() {
    let (s, source, dir) = win_history(false);
    make_dir_link(
        &source.join("projects"),
        &dir.join("projects.cswap-link-staging"),
    )
    .unwrap();
    let m = mgr(&s, false);
    *m.hooks.migration_lock.borrow_mut() = Some(std::sync::Arc::new(|| Ok(false)));
    m.sync_sharing(&dir, true, true);
    assert!(is_link(&dir.join("projects.cswap-link-staging")));
    assert!(is_link(&dir.join("projects")));
}

#[test]
fn a_failed_rename_is_retried_as_a_direct_link() {
    let (s, source, dir) = win_history(false);
    own(&dir);
    let m = mgr(&s, false);
    fail_at(&m, |p| match p {
        Point::Replace { .. } => Err(denied("Access is denied")),
        _ => Ok(()),
    });
    m.sync_sharing(&dir, true, true);
    assert!(is_link(&dir.join("projects")));
    assert!(link_points_at(
        &dir.join("projects"),
        &source.join("projects")
    ));
    assert_eq!(
        read(source.join("projects/-home-user-app/bbb.jsonl")),
        "profile-b\n"
    );
    assert!(no_staging_left(&dir, "projects"));
}

#[test]
fn when_the_link_cannot_be_installed_the_next_launch_links_it() {
    let (s, source, dir) = win_history(false);
    own(&dir);
    let m = mgr(&s, false);
    fail_at(&m, |p| match p {
        Point::Replace { .. } => Err(denied("Access is denied")),
        Point::MakeLink { dest, .. } if dest.file_name().is_some_and(|n| n == "projects") => {
            Err(denied("Access is denied"))
        }
        _ => Ok(()),
    });
    m.sync_sharing(&dir, true, true);
    assert_eq!(
        read(source.join("projects/-home-user-app/bbb.jsonl")),
        "profile-b\n"
    );
    assert!(!dir.join("projects").exists());
    assert!(no_staging_left(&dir, "projects"));
    assert!(s.stdout().contains("linking it back failed"));

    *m.hooks.faults.borrow_mut() = None;
    m.sync_sharing(&dir, true, true);
    assert!(is_link(&dir.join("projects")));
}

// -- TestShareHistoryWindowsSymlinks -----------------------------------------

#[test]
fn with_symlinks_both_history_items_are_linked() {
    let (s, source, dir) = win_history(true);
    mgr(&s, true).sync_sharing(&dir, true, true);
    assert!(is_link(&dir.join("projects")));
    assert!(dir.join("history.jsonl").is_symlink());
    assert!(link_points_at(
        &dir.join("history.jsonl"),
        &source.join("history.jsonl")
    ));
    let items = manifest_items(&dir);
    assert!(items.contains(&"projects".into()) && items.contains(&"history.jsonl".into()));
    assert_eq!(json_of(dir.join(SHARE_MANIFEST))["mode"], "symlink");
    assert!(!s.stdout().contains("stays per-account"));
}

#[test]
fn with_symlinks_the_own_history_file_is_merged_then_linked() {
    let (s, source, dir) = win_history(true);
    write(
        dir.join("history.jsonl"),
        "{\"p\": \"main\"}\n{\"p\": \"profile\"}\n",
    );
    mgr(&s, true).sync_sharing(&dir, true, true);
    assert!(dir.join("history.jsonl").is_symlink());
    let text = read(source.join("history.jsonl"));
    assert_eq!(
        text.lines().filter(|l| *l == "{\"p\": \"main\"}").count(),
        1
    );
    assert!(text.contains("{\"p\": \"profile\"}"));
}

#[test]
fn with_symlinks_resync_leaves_correct_links_alone() {
    let (s, _, dir) = win_history(true);
    let m = mgr(&s, true);
    m.sync_sharing(&dir, true, true);
    let removed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let seen = removed.clone();
    fail_at(&m, move |p| {
        if let Point::RemoveLink { link } = p {
            seen.lock().unwrap().push(link.to_path_buf());
        }
        Ok(())
    });
    m.sync_sharing(&dir, true, true);
    assert!(removed.lock().unwrap().is_empty());
}

#[test]
fn with_symlinks_a_link_that_cannot_be_made_leaves_the_history_where_it_was() {
    let (s, source, dir) = win_history(true);
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
    let m = mgr(&s, true);
    fail_at(&m, |p| match p {
        Point::MakeLink { dest, .. }
            if dest
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("history.jsonl") =>
        {
            Err(denied("A required privilege is not held by the client"))
        }
        _ => Ok(()),
    });
    m.sync_sharing(&dir, true, true);
    assert_eq!(read(dir.join("history.jsonl")), "{\"p\": \"profile\"}\n");
    assert_eq!(read(source.join("history.jsonl")), "{\"p\": \"main\"}\n");
    assert!(no_staging_left(&dir, "history.jsonl"));
    assert!(s.stdout().contains("could not be linked here"));
    assert!(!manifest_items(&dir).contains(&"history.jsonl".into()));

    *m.hooks.faults.borrow_mut() = None;
    m.sync_sharing(&dir, true, true);
    assert!(dir.join("history.jsonl").is_symlink());
    assert!(read(source.join("history.jsonl")).contains("{\"p\": \"profile\"}"));
}
