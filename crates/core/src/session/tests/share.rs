//! `TestSharingPosix`, `TestSharingWindowsMode` (Windows without the symlink
//! privilege, run on any host: a symlink stands in for the junction) and
//! `test_manifest_interrupted_mid_write_leaves_no_temp`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::kit::*;
use crate::Platform;
use crate::fsutil::{is_link, link_points_at};
use crate::session::{SHARE_MANIFEST, SessionManager};

/// `share_setup`: sources in `~/.claude` and an existing profile dir.
fn share_setup(platform: Platform) -> (S, PathBuf, PathBuf) {
    let s = S::on(platform);
    let source = s.source();
    write(source.join("settings.json"), "{}");
    write(source.join("CLAUDE.md"), "# memory");
    write(source.join("skills").join("a.md"), "skill");
    let dir = s.session_dir();
    std::fs::create_dir_all(&dir).unwrap();
    (s, source, dir)
}

fn items(dir: &std::path::Path) -> std::collections::BTreeSet<String> {
    manifest_items(dir).into_iter().collect()
}

fn set(names: &[&str]) -> std::collections::BTreeSet<String> {
    names.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn links_existing_sources_only() {
    let (s, _source, dir) = share_setup(Platform::MacOs);
    s.mgr().sync_sharing(&dir, true, false);
    assert!(dir.join("settings.json").is_symlink());
    assert!(dir.join("CLAUDE.md").is_symlink());
    assert!(dir.join("skills").is_symlink());
    assert!(!dir.join("keybindings.json").exists());
    assert_eq!(items(&dir), set(&["settings.json", "CLAUDE.md", "skills"]));
    assert_eq!(json_of(dir.join(SHARE_MANIFEST))["mode"], "symlink");
}

#[test]
fn idempotent() {
    let (s, source, dir) = share_setup(Platform::MacOs);
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    m.sync_sharing(&dir, true, false);
    assert_eq!(
        readlink(dir.join("settings.json")),
        source.join("settings.json")
    );
}

#[test]
fn prunes_when_source_vanishes() {
    let (s, source, dir) = share_setup(Platform::MacOs);
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    std::fs::remove_file(source.join("CLAUDE.md")).unwrap();
    m.sync_sharing(&dir, true, false);
    assert!(!dir.join("CLAUDE.md").is_symlink());
    assert!(!items(&dir).contains("CLAUDE.md"));
}

#[test]
fn never_touches_user_data() {
    let (s, _source, dir) = share_setup(Platform::MacOs);
    write(dir.join("CLAUDE.md"), "session-private memory");
    s.mgr().sync_sharing(&dir, true, false);
    assert!(!dir.join("CLAUDE.md").is_symlink());
    assert_eq!(read(dir.join("CLAUDE.md")), "session-private memory");
    assert!(s.stdout().contains("Not sharing CLAUDE.md"));
    assert!(!items(&dir).contains("CLAUDE.md"));
}

#[test]
fn no_share_removes_only_managed() {
    let (s, _source, dir) = share_setup(Platform::MacOs);
    write(dir.join("private.txt"), "keep me");
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    m.sync_sharing(&dir, false, false);
    assert!(!dir.join("settings.json").exists());
    assert!(!dir.join("skills").exists());
    assert_eq!(read(dir.join("private.txt")), "keep me");
    assert!(!dir.join(SHARE_MANIFEST).exists());
}

#[test]
fn repoints_a_managed_link_gone_stale() {
    let (s, source, dir) = share_setup(Platform::MacOs);
    let elsewhere = s.home().join("elsewhere.json");
    write(&elsewhere, "{}");
    symlink(&elsewhere, dir.join("settings.json"));
    write(
        dir.join(SHARE_MANIFEST),
        r#"{"items": ["settings.json"], "mode": "symlink"}"#,
    );
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(
        readlink(dir.join("settings.json")),
        source.join("settings.json")
    );
}

#[test]
fn a_link_of_the_users_own_is_left_alone() {
    let (s, _source, dir) = share_setup(Platform::MacOs);
    let elsewhere = s.home().join("elsewhere.json");
    write(&elsewhere, r#"{"mine": true}"#);
    symlink(&elsewhere, dir.join("settings.json"));
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(readlink(dir.join("settings.json")), elsewhere);
    assert_eq!(read(&elsewhere), r#"{"mine": true}"#);
    assert!(s.stdout().contains("Not sharing settings.json"));
    assert!(!items(&dir).contains("settings.json"));
}

#[test]
fn links_to_resolved_target_when_source_is_symlink() {
    let (s, source, dir) = share_setup(Platform::MacOs);
    let real = s.home().join("dotfiles").join("settings.json");
    write(&real, r#"{"real": true}"#);
    std::fs::remove_file(source.join("settings.json")).unwrap();
    symlink(&real, source.join("settings.json"));
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(
        readlink(dir.join("settings.json")),
        std::fs::canonicalize(&real).unwrap()
    );
}

#[test]
fn repoints_existing_link_to_resolved_target() {
    let (s, source, dir) = share_setup(Platform::MacOs);
    let real = s.home().join("dotfiles").join("settings.json");
    write(&real, "{}");
    std::fs::remove_file(source.join("settings.json")).unwrap();
    symlink(&real, source.join("settings.json"));
    symlink(source.join("settings.json"), dir.join("settings.json"));
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(
        readlink(dir.join("settings.json")),
        std::fs::canonicalize(&real).unwrap()
    );
}

// -- TestSharingWindowsMode --------------------------------------------------

fn windows() -> (S, PathBuf, PathBuf) {
    share_setup(Platform::Windows)
}

#[test]
fn win_files_are_copies_and_directories_links() {
    let (s, source, dir) = windows();
    s.mgr().sync_sharing(&dir, true, false);
    assert!(dir.join("settings.json").is_file());
    assert!(!is_link(&dir.join("settings.json")));
    assert!(is_link(&dir.join("skills")));
    assert!(link_points_at(&dir.join("skills"), &source.join("skills")));
    assert_eq!(read(dir.join("skills").join("a.md")), "skill");
    assert_eq!(items(&dir), set(&["settings.json", "CLAUDE.md", "skills"]));
    assert_eq!(json_of(dir.join(SHARE_MANIFEST))["mode"], "copy");
}

#[test]
fn win_a_directory_link_is_live_both_ways() {
    let (s, source, dir) = windows();
    s.mgr().sync_sharing(&dir, true, false);
    write(source.join("skills").join("new.md"), "added later");
    write(dir.join("skills").join("from-session.md"), "written inside");
    assert_eq!(read(dir.join("skills").join("new.md")), "added later");
    assert_eq!(
        read(source.join("skills").join("from-session.md")),
        "written inside"
    );
}

#[test]
fn win_resync_overwrites_managed_copies() {
    let (s, source, dir) = windows();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    write(source.join("settings.json"), r#"{"changed": true}"#);
    m.sync_sharing(&dir, true, false);
    assert_eq!(read(dir.join("settings.json")), r#"{"changed": true}"#);
}

fn track_removed_links(m: &SessionManager<'_>) -> Arc<Mutex<Vec<String>>> {
    let removed = Arc::new(Mutex::new(Vec::new()));
    let seen = removed.clone();
    fail_at(m, move |p| {
        if let Point::RemoveLink { link } = p {
            seen.lock()
                .unwrap()
                .push(link.file_name().unwrap().to_string_lossy().into_owned());
        }
        Ok(())
    });
    removed
}

#[test]
fn win_resync_keeps_a_correct_directory_link() {
    let (s, _source, dir) = windows();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    let removed = track_removed_links(&m);
    m.sync_sharing(&dir, true, false);
    assert!(removed.lock().unwrap().is_empty());
    assert!(is_link(&dir.join("skills")));
}

#[test]
fn win_a_managed_copy_becomes_a_link() {
    let (s, source, dir) = windows();
    let m = s.mgr();
    m.hooks.can_junction.set(Some(false));
    m.sync_sharing(&dir, true, false);
    assert!(dir.join("skills").is_dir());
    assert!(!is_link(&dir.join("skills")));
    assert_eq!(read(dir.join("skills").join("a.md")), "skill");

    m.hooks.can_junction.set(Some(true));
    m.sync_sharing(&dir, true, false);
    assert!(is_link(&dir.join("skills")));
    assert_eq!(read(source.join("skills").join("a.md")), "skill");
}

#[test]
fn win_a_hand_made_link_to_the_same_place_is_adopted() {
    let (s, source, dir) = windows();
    crate::fsutil::make_dir_link(&source.join("skills"), &dir.join("skills")).unwrap();
    s.mgr().sync_sharing(&dir, true, false);
    assert!(items(&dir).contains("skills"));
    assert!(is_link(&dir.join("skills")));
}

#[test]
fn win_a_hand_made_link_elsewhere_is_left_alone() {
    let (s, _source, dir) = windows();
    let elsewhere = s.h.tmp.path().join("elsewhere");
    write(elsewhere.join("mine.md"), "mine");
    crate::fsutil::make_dir_link(&elsewhere, &dir.join("skills")).unwrap();
    s.mgr().sync_sharing(&dir, true, false);
    assert!(link_points_at(&dir.join("skills"), &elsewhere));
    assert_eq!(read(elsewhere.join("mine.md")), "mine");
    assert!(
        s.stdout()
            .contains("Not sharing skills: the session profile already has its own link")
    );
    assert!(!items(&dir).contains("skills"));
}

#[test]
fn win_a_managed_link_gone_stale_is_repointed() {
    let (s, source, dir) = windows();
    let elsewhere = s.h.tmp.path().join("elsewhere");
    write(elsewhere.join("mine.md"), "mine");
    crate::fsutil::make_dir_link(&elsewhere, &dir.join("skills")).unwrap();
    write(
        dir.join(SHARE_MANIFEST),
        r#"{"items": ["skills"], "mode": "copy"}"#,
    );
    s.mgr().sync_sharing(&dir, true, false);
    assert!(link_points_at(&dir.join("skills"), &source.join("skills")));
    assert_eq!(read(elsewhere.join("mine.md")), "mine");
}

#[test]
fn win_a_directory_link_that_fails_falls_back_to_a_copy() {
    let (s, _source, dir) = windows();
    let m = s.mgr();
    m.hooks.can_junction.set(Some(false));
    m.sync_sharing(&dir, true, false); // a managed copy, as before
    m.hooks.can_junction.set(Some(true));
    fail_at(&m, |p| match p {
        Point::MakeDirLink { .. } => Err(denied("The request is not supported")),
        _ => Ok(()),
    });
    m.sync_sharing(&dir, true, false);
    assert!(dir.join("skills").is_dir());
    assert!(!is_link(&dir.join("skills")));
    assert_eq!(read(dir.join("skills").join("a.md")), "skill");
    assert!(items(&dir).contains("skills"));
}

#[test]
fn win_a_real_directory_in_the_profile_is_left_alone() {
    let (s, _source, dir) = windows();
    write(dir.join("skills").join("own.md"), "own");
    s.mgr().sync_sharing(&dir, true, false);
    assert!(s.stdout().contains("Not sharing skills"));
    assert!(!is_link(&dir.join("skills")));
    assert_eq!(read(dir.join("skills").join("own.md")), "own");
}

#[test]
fn win_no_share_removes_copies_and_links_but_not_their_targets() {
    let (s, source, dir) = windows();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    m.sync_sharing(&dir, false, false);
    assert!(!dir.join("settings.json").exists());
    assert!(!dir.join("skills").exists());
    assert!(!is_link(&dir.join("skills")));
    assert_eq!(read(source.join("skills").join("a.md")), "skill");
}

// -- TestShareHistoryWindowsSymlinks: files_are_symlinks_too, copies become links

#[test]
fn win_with_the_privilege_files_are_symlinks_and_copies_become_links() {
    let (s, source, dir) = windows();
    let m = s.mgr();
    m.sync_sharing(&dir, true, false);
    assert!(dir.join("settings.json").is_file());
    assert!(!is_link(&dir.join("settings.json")));

    m.hooks.can_symlink.set(Some(true));
    m.sync_sharing(&dir, true, false);
    assert!(dir.join("settings.json").is_symlink());
    assert!(dir.join("CLAUDE.md").is_symlink());
    assert!(is_link(&dir.join("skills")));
    write(source.join("settings.json"), r#"{"changed": true}"#);
    assert_eq!(read(dir.join("settings.json")), r#"{"changed": true}"#);
    assert_eq!(json_of(dir.join(SHARE_MANIFEST))["mode"], "symlink");
}

#[test]
fn manifest_write_leaves_no_temp_and_a_failure_is_not_fatal() {
    let (s, _source, dir) = share_setup(Platform::Linux);
    let m = s.mgr();
    m.write_manifest(&dir.join(SHARE_MANIFEST), &["settings.json".into()]);
    let temps: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(temps.is_empty());
    // A directory squatting on the name: the write fails quietly.
    std::fs::remove_file(dir.join(SHARE_MANIFEST)).unwrap();
    std::fs::create_dir(dir.join(SHARE_MANIFEST)).unwrap();
    m.write_manifest(&dir.join(SHARE_MANIFEST), &["settings.json".into()]);
}
