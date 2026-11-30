//! `TestShareHistoryPosix`, `TestHistoryMergeSharesTheDestination` (minus the
//! two thread races, see below), `TestHistoryMergeNeverLooksThroughLinks`,
//! `TestShareHistoryIsTheDefault`.
//!
//! Not ported: `test_two_profiles_merging_one_path_do_not_overwrite_each_other`
//! and `test_two_stores_merging_into_one_home_share_the_lock` drive two
//! threads through a patched `shutil.move` and `FileLock`; the lock they pin is
//! [`crate::locking::FileLock`] on [`MIGRATION_LOCK`] in `~/.claude`, which
//! `migration_lock_is_in_the_shared_tree` checks directly.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::kit::*;
use crate::Platform;
use crate::locking::FileLock;
use crate::session::{
    HISTORY_ITEMS, MIGRATION_LOCK, QUARANTINE_DIRNAME, RunOptions, SHARE_MANIFEST, SessionManager,
};

const OLDER: &str = "{\"timestamp\": \"2026-07-21T20:00:00.000Z\"}\n";
const NEWER: &str = "{\"timestamp\": \"2026-07-23T20:00:00.000Z\"}\n";
const OPT_OUT: &str = "cswap config set run.shareHistory false";

/// `history_setup`: `share_setup` plus history in `~/.claude`.
fn history_setup() -> (S, PathBuf, PathBuf) {
    let s = S::on(Platform::MacOs);
    let source = s.source();
    write(source.join("settings.json"), "{}");
    write(source.join("CLAUDE.md"), "# memory");
    write(source.join("skills/a.md"), "skill");
    write(source.join("projects/-home-user-app/aaa.jsonl"), "main-a\n");
    write(source.join("history.jsonl"), "{\"p\": \"main\"}\n");
    let dir = s.session_dir();
    std::fs::create_dir_all(&dir).unwrap();
    (s, source, dir)
}

fn conflicts(s: &S) -> PathBuf {
    s.backup().join(QUARANTINE_DIRNAME)
}

fn parked_bodies(s: &S, name: &str) -> Vec<String> {
    let mut v: Vec<String> = rglob(&conflicts(s), name).iter().map(read).collect();
    v.sort();
    v
}

/// Quarantined copies of `name`, relative to their run dir.
fn parked(s: &S, name: &str) -> Vec<PathBuf> {
    let root = conflicts(s);
    let Ok(runs) = std::fs::read_dir(&root) else {
        return vec![];
    };
    let mut runs: Vec<PathBuf> = runs.flatten().map(|e| e.path()).collect();
    runs.sort();
    runs.iter()
        .flat_map(|run| {
            rglob(run, name)
                .into_iter()
                .map(move |p| p.strip_prefix(run).unwrap().to_path_buf())
        })
        .collect()
}

fn sync(m: &SessionManager<'_>, dir: &Path) {
    m.sync_sharing(dir, true, true);
}

fn own_history(dir: &Path) -> PathBuf {
    let own = dir.join("projects/-home-user-app");
    write(own.join("bbb.jsonl"), "profile-b\n");
    own
}

fn collide(s: &S, dir: &Path, rel: &str, shared_body: &str, profile_body: &str) -> PathBuf {
    let shared = s.source().join("projects").join(rel);
    write(&shared, shared_body);
    write(dir.join("projects").join(rel), profile_body);
    shared
}

// -- TestShareHistoryPosix ---------------------------------------------------

#[test]
fn not_shared_when_turned_off() {
    let (s, _, dir) = history_setup();
    s.mgr().sync_sharing(&dir, true, false);
    assert!(!dir.join("projects").exists());
    assert!(!dir.join("history.jsonl").exists());
    assert!(!manifest_items(&dir).contains(&"projects".into()));
}

#[test]
fn links_history_items() {
    let (s, source, dir) = history_setup();
    sync(&s.mgr(), &dir);
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));
    assert_eq!(
        readlink(dir.join("history.jsonl")),
        source.join("history.jsonl")
    );
    let items = manifest_items(&dir);
    assert!(items.contains(&"projects".into()) && items.contains(&"history.jsonl".into()));
}

#[test]
fn creates_missing_source_with_claude_code_modes() {
    let s = S::on(Platform::MacOs);
    let dir = s.session_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let source = s.source();
    sync(&s.mgr(), &dir);
    assert!(source.join("projects").is_dir());
    assert!(source.join("history.jsonl").is_file());
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(source.join("projects")), 0o700);
    assert_eq!(mode(source.join("history.jsonl")), 0o600);
}

#[test]
fn merge_creates_dirs_and_files_with_claude_code_modes() {
    let s = S::on(Platform::MacOs);
    let dir = s.session_dir();
    write(
        dir.join("projects/-home-user-app/sess1/agent.jsonl"),
        "profile\n",
    );
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
    sync(&s.mgr(), &dir);
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let source = s.source();
    for created in [
        source.join("projects"),
        source.join("projects/-home-user-app"),
        source.join("projects/-home-user-app/sess1"),
    ] {
        assert_eq!(mode(created), 0o700);
    }
    assert_eq!(mode(source.join("history.jsonl")), 0o600);
}

#[test]
fn merges_existing_profile_history() {
    let (s, source, dir) = history_setup();
    write(dir.join("projects/-home-user-app/bbb.jsonl"), "profile-b\n");
    write(
        dir.join("projects/-home-user-other/ccc.jsonl"),
        "profile-c\n",
    );
    write(
        dir.join("history.jsonl"),
        "{\"p\": \"main\"}\n{\"p\": \"profile\"}\n",
    );
    sync(&s.mgr(), &dir);
    let merged = source.join("projects");
    assert_eq!(read(merged.join("-home-user-app/aaa.jsonl")), "main-a\n");
    assert_eq!(read(merged.join("-home-user-app/bbb.jsonl")), "profile-b\n");
    assert_eq!(
        read(merged.join("-home-user-other/ccc.jsonl")),
        "profile-c\n"
    );
    assert_eq!(
        readlink(dir.join("history.jsonl")),
        source.join("history.jsonl")
    );
    let text = read(source.join("history.jsonl"));
    assert_eq!(
        text.lines().filter(|l| *l == "{\"p\": \"main\"}").count(),
        1
    );
    assert!(text.lines().any(|l| l == "{\"p\": \"profile\"}"));
    assert_eq!(readlink(dir.join("projects")), merged);
    assert!(s.stdout().contains("conversation history is now shared"));
}

#[test]
fn merge_collision_keeps_target() {
    let (s, source, dir) = history_setup();
    write(
        dir.join("projects/-home-user-app/aaa.jsonl"),
        "profile-duplicate\n",
    );
    sync(&s.mgr(), &dir);
    assert_eq!(
        read(source.join("projects/-home-user-app/aaa.jsonl")),
        "main-a\n"
    );
    assert!(dir.join("projects").is_symlink());
}

#[test]
fn merge_keeps_an_unterminated_shared_line_whole() {
    let (s, source, dir) = history_setup();
    write(source.join("history.jsonl"), "{\"p\": \"main\"}");
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
    sync(&s.mgr(), &dir);
    assert_eq!(
        read(source.join("history.jsonl")),
        "{\"p\": \"main\"}\n{\"p\": \"profile\"}\n"
    );
}

#[test]
fn merge_skipped_when_either_history_is_byte_corrupt() {
    for corrupt_side in ["profile", "shared"] {
        let (s, source, dir) = history_setup();
        let bad: &[u8] = b"{\"p\": \"\xff\xfe\"}\n";
        if corrupt_side == "profile" {
            std::fs::write(dir.join("history.jsonl"), bad).unwrap();
        } else {
            std::fs::write(source.join("history.jsonl"), bad).unwrap();
            write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
        }
        let before = std::fs::read(dir.join("history.jsonl")).unwrap();
        sync(&s.mgr(), &dir);
        assert_eq!(std::fs::read(dir.join("history.jsonl")).unwrap(), before);
        assert!(dir.join("settings.json").is_symlink());
        assert!(!manifest_items(&dir).contains(&"history.jsonl".into()));
    }
}

#[test]
fn merge_deferred_while_profile_live() {
    let (s, _, dir) = history_setup();
    write(dir.join("projects/x.jsonl"), "live\n");
    let m = s.mgr();
    scans(&m, vec![blocker(1, "live", "/tmp", 0)], 0);
    sync(&m, &dir);
    assert!(!dir.join("projects").is_symlink());
    assert_eq!(read(dir.join("projects/x.jsonl")), "live\n");
    assert!(!manifest_items(&dir).contains(&"projects".into()));
}

#[test]
fn deferral_names_the_blocking_session_and_the_command() {
    let (s, _, dir) = history_setup();
    own_history(&dir);
    let m = s.mgr();
    let started = 1_785_041_704_563_i64;
    scans(
        &m,
        vec![blocker(
            63802,
            "abc",
            "/Users/matt/Documents/GitHub/soribashi",
            started,
        )],
        0,
    );
    sync(&m, &dir);
    let out = s.stdout();
    assert!(out.contains("63802"));
    assert!(out.contains("soribashi"));
    assert!(out.contains("then relaunch:  cswap run 2\n"));
    use chrono::TimeZone;
    let local = chrono::Local.timestamp_millis_opt(started).unwrap();
    assert!(out.contains(&local.format("%Y-%m-%d %H:%M").to_string()));
    assert_eq!(out.matches("keeps its own").count(), 1);
    assert_eq!(out.matches(OPT_OUT).count(), 1, "the opt-out is named too");
}

#[test]
fn migration_rechecks_liveness_under_the_lock() {
    let (s, _, dir) = history_setup();
    let own = own_history(&dir);
    let m = s.mgr();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = calls.clone();
    *m.hooks.scan.borrow_mut() = Some(Arc::new(move |_| {
        // Quiescent on the pre-lock look, busy once the lock is held.
        if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            (vec![], 0)
        } else {
            (vec![blocker(2, "a-session", "/tmp", 0)], 0)
        }
    }));
    sync(&m, &dir);
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    assert!(
        own.join("bbb.jsonl").exists(),
        "the migration must not have run"
    );
    assert!(!dir.join("projects").is_symlink());
}

#[test]
fn migration_does_not_deadlock_against_the_bootstrap_lock() {
    let (s, source, dir) = history_setup();
    own_history(&dir);
    let _bootstrap =
        FileLock::hold(&s.h.env, &s.sw().lock_file, std::time::Duration::ZERO).unwrap();
    sync(&s.mgr(), &dir);
    let merged = source.join("projects/-home-user-app");
    assert_eq!(read(merged.join("aaa.jsonl")), "main-a\n");
    assert_eq!(read(merged.join("bbb.jsonl")), "profile-b\n");
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));
}

#[test]
fn migration_lock_is_in_the_shared_tree() {
    let (s, source, dir) = history_setup();
    own_history(&dir);
    sync(&s.mgr(), &dir);
    assert!(source.join(MIGRATION_LOCK).exists(), "kept, never deleted");
}

#[test]
fn last_merge_counts_accumulate_across_history_items() {
    let (s, source, dir) = history_setup();
    write(source.join("projects/-home-user-app/aaa.jsonl"), OLDER);
    write(dir.join("projects/-home-user-app/aaa.jsonl"), NEWER);
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
    let m = s.mgr();
    sync(&m, &dir);
    let (moved, quarantined, run_dir) = m.last_merge_counts.borrow().clone();
    assert_eq!((moved, quarantined), (1, 1));
    assert!(run_dir.is_some());
}

#[test]
fn migration_lock_timeout_degrades_instead_of_raising() {
    let (s, source, dir) = history_setup();
    let own = own_history(&dir);
    // A peer merging into the same shared tree holds the lock.
    let _peer = FileLock::hold(
        &s.h.env,
        &source.join(MIGRATION_LOCK),
        std::time::Duration::ZERO,
    )
    .unwrap();
    sync(&s.mgr(), &dir);
    assert!(own.join("bbb.jsonl").exists());
    assert!(!dir.join("projects").is_symlink());
    let out = s.stdout();
    assert!(out.contains("merging history into"));
    assert!(out.contains("relaunch:  cswap run 2\n"));
}

#[test]
fn peer_removed_dest_while_we_waited_on_the_lock() {
    let (s, source, dir) = history_setup();
    own_history(&dir);
    let m = s.mgr();
    let projects = dir.join("projects");
    *m.hooks.lock_held.borrow_mut() = Some(Arc::new(move || {
        std::fs::remove_dir_all(&projects).unwrap();
    }));
    sync(&m, &dir);
    assert!(dir.join("projects").is_symlink());
    assert_eq!(
        read(source.join("projects/-home-user-app/aaa.jsonl")),
        "main-a\n"
    );
}

#[test]
fn peer_linked_dest_while_we_waited_on_the_lock() {
    let (s, source, dir) = history_setup();
    own_history(&dir);
    let m = s.mgr();
    let (projects, shared) = (dir.join("projects"), source.join("projects"));
    *m.hooks.lock_held.borrow_mut() = Some(Arc::new(move || {
        std::fs::remove_dir_all(&projects).unwrap();
        symlink(&shared, &projects);
    }));
    sync(&m, &dir);
    assert!(!conflicts(&s).exists());
    assert_eq!(
        read(source.join("projects/-home-user-app/aaa.jsonl")),
        "main-a\n"
    );
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));
}

#[test]
fn toggle_off_removes_links_keeps_data() {
    let (s, source, dir) = history_setup();
    let m = s.mgr();
    sync(&m, &dir);
    m.sync_sharing(&dir, true, false);
    assert!(!dir.join("projects").exists());
    assert!(!dir.join("history.jsonl").exists());
    assert!(source.join("projects/-home-user-app/aaa.jsonl").exists());
    assert!(dir.join("settings.json").is_symlink());
}

#[test]
fn share_history_independent_of_no_share() {
    let (s, _, dir) = history_setup();
    s.mgr().sync_sharing(&dir, false, true);
    assert!(dir.join("projects").is_symlink());
    assert!(!dir.join("settings.json").exists());
}

#[test]
fn stale_manifest_never_deletes_real_history() {
    let (s, source, dir) = history_setup();
    own_history(&dir);
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
    write(
        dir.join(SHARE_MANIFEST),
        r#"{"items": ["projects", "history.jsonl"], "mode": "symlink"}"#,
    );
    sync(&s.mgr(), &dir);
    assert_eq!(
        read(source.join("projects/-home-user-app/bbb.jsonl")),
        "profile-b\n"
    );
    assert!(read(source.join("history.jsonl")).contains("{\"p\": \"profile\"}"));
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));
}

#[test]
fn toggle_off_with_stale_manifest_keeps_real_history() {
    let (s, _, dir) = history_setup();
    let own = own_history(&dir);
    write(
        dir.join(SHARE_MANIFEST),
        r#"{"items": ["projects"], "mode": "symlink"}"#,
    );
    s.mgr().sync_sharing(&dir, true, false);
    assert_eq!(read(own.join("bbb.jsonl")), "profile-b\n");
}

#[test]
fn collisions_keep_the_newer_copy_and_record_provenance() {
    for (shared_body, profile_body, side) in [(OLDER, NEWER, "shared"), (NEWER, OLDER, "profile")] {
        let (s, _, dir) = history_setup();
        let shared = collide(
            &s,
            &dir,
            "-home-user-app/aaa.jsonl",
            shared_body,
            profile_body,
        );
        sync(&s.mgr(), &dir);
        assert!(read(&shared).contains("2026-07-23"));
        let q = rglob(&conflicts(&s), "aaa.jsonl");
        assert_eq!(q.len(), 1);
        assert!(read(&q[0]).contains("2026-07-21"));
        let other = if side == "shared" {
            "profile"
        } else {
            "shared"
        };
        let text = q[0].to_string_lossy().into_owned();
        assert!(text.contains(&format!("/{side}/")) && !text.contains(&format!("/{other}/")));
        assert!(dir.join("projects").is_symlink(), "the merge ran");
    }
}

#[test]
fn quarantine_never_overwrites_an_earlier_quarantine() {
    let (s, _, _) = history_setup();
    let m = s.mgr();
    let run_dir = conflicts(&s).join("same-granule");
    std::fs::create_dir_all(&run_dir).unwrap();
    let rel = Path::new("-home-user-app/aaa.jsonl");
    let first = s.h.tmp.path().join("first.jsonl");
    let second = s.h.tmp.path().join("second.jsonl");
    write(&first, "first-loser\n");
    write(&second, "second-loser\n");
    let a = m.quarantine(&first, rel, &run_dir, "profile").unwrap();
    let b = m.quarantine(&second, rel, &run_dir, "profile").unwrap();
    assert_ne!(a, b);
    assert_eq!(read(&a), "first-loser\n");
    assert_eq!(read(&b), "second-loser\n");
    assert!(b.ends_with("aaa.2.jsonl"));
}

#[test]
fn merge_return_counts() {
    for (shared_body, profile_body, want, side) in [
        (OLDER, NEWER, (1, 1), "shared"),
        (NEWER, OLDER, (0, 1), "profile"),
    ] {
        let (s, _, _) = history_setup();
        let t = s.h.tmp.path();
        let (src, dest) = (t.join("shared/projects"), t.join("profile/projects"));
        write(src.join("-home-user-app/aaa.jsonl"), shared_body);
        write(dest.join("-home-user-app/aaa.jsonl"), profile_body);
        let (moved, quarantined, run_dir) = s.mgr().merge_history_into_source(&src, &dest).unwrap();
        assert_eq!((moved, quarantined), want);
        let run_dir = run_dir.unwrap();
        assert!(read(src.join("-home-user-app/aaa.jsonl")).contains("2026-07-23"));
        assert!(read(run_dir.join(side).join("-home-user-app/aaa.jsonl")).contains("2026-07-21"));
    }
}

// -- TestHistoryMergeSharesTheDestination ------------------------------------

#[test]
fn a_lock_that_cannot_be_opened_skips_the_merge_not_the_launch() {
    let (s, _, dir) = history_setup();
    let own = own_history(&dir);
    let m = s.mgr();
    *m.hooks.migration_lock.borrow_mut() = Some(Arc::new(|| Err(denied("read-only file system"))));
    sync(&m, &dir);
    assert_eq!(read(own.join("bbb.jsonl")), "profile-b\n");
    assert!(!dir.join("projects").is_symlink());
    assert!(s.stdout().contains("could not be locked"));
}

#[test]
fn the_link_is_installed_before_the_lock_is_released() {
    let (s, _, dir) = history_setup();
    own_history(&dir);
    let m = s.mgr();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (log, projects) = (seen.clone(), dir.join("projects"));
    *m.hooks.lock_release.borrow_mut() = Some(Arc::new(move || {
        log.lock().unwrap().push(projects.is_symlink());
    }));
    sync(&m, &dir);
    assert_eq!(seen.lock().unwrap().as_slice(), [true]);
}

#[test]
fn a_profile_with_nothing_to_merge_does_not_wait_on_the_lock() {
    let (s, source, dir) = history_setup();
    let _peer = FileLock::hold(
        &s.h.env,
        &source.join(MIGRATION_LOCK),
        std::time::Duration::ZERO,
    )
    .unwrap();
    sync(&s.mgr(), &dir);
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));
    assert_eq!(
        readlink(dir.join("history.jsonl")),
        source.join("history.jsonl")
    );
}

#[test]
fn a_transcript_a_live_default_login_session_is_writing_stays_in_place() {
    let (s, source, dir) = history_setup();
    let shared = collide(&s, &dir, "-home-user-app/aaa.jsonl", OLDER, NEWER);
    live_record(&source, "aaa");
    sync(&s.mgr(), &dir);
    assert_eq!(read(&shared), OLDER);
    assert_eq!(
        parked(&s, "aaa.jsonl"),
        [PathBuf::from("profile/-home-user-app/aaa.jsonl")]
    );
    assert_eq!(parked_bodies(&s, "aaa.jsonl"), [NEWER]);
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));
}

#[test]
fn a_session_in_a_linked_peer_profile_protects_the_shared_copy_too() {
    let (s, _, dir) = history_setup();
    let shared = collide(&s, &dir, "-home-user-app/aaa.jsonl", OLDER, NEWER);
    let m = s.mgr();
    live_record(&m.sessions_dir.join("3-account3_example.com"), "aaa");
    sync(&m, &dir);
    assert_eq!(read(&shared), OLDER);
    assert_eq!(parked_bodies(&s, "aaa.jsonl"), [NEWER]);
}

#[test]
fn a_live_sessions_subagent_transcript_stays_in_place() {
    let (s, source, dir) = history_setup();
    let rel = "-home-user-app/aaa/subagents/agent-1.jsonl";
    let shared = collide(&s, &dir, rel, OLDER, NEWER);
    live_record(&source, "aaa");
    sync(&s.mgr(), &dir);
    assert_eq!(read(&shared), OLDER);
    assert_eq!(
        parked(&s, "agent-1.jsonl"),
        [Path::new("profile").join(rel)]
    );
}

#[test]
fn an_unreadable_session_record_keeps_every_shared_copy() {
    let (s, source, dir) = history_setup();
    let shared = collide(&s, &dir, "-home-user-app/aaa.jsonl", OLDER, NEWER);
    write(source.join("sessions/4242.json"), "{not json");
    sync(&s.mgr(), &dir);
    assert_eq!(read(&shared), OLDER);
    assert_eq!(parked_bodies(&s, "aaa.jsonl"), [NEWER]);
}

#[test]
fn a_session_that_resumes_mid_merge_keeps_its_transcript() {
    let (s, source, dir) = history_setup();
    let first = collide(&s, &dir, "-home-user-app/zzz.jsonl", OLDER, NEWER);
    let second = collide(&s, &dir, "-home-user-app/aaa.jsonl", OLDER, NEWER);
    live_record(&source, "some-other-session");
    let m = s.mgr();
    let src = source.clone();
    fail_at(&m, move |p| {
        if let Point::QuarantineAfter { rel } = p
            && rel.ends_with("zzz.jsonl")
        {
            live_record(&src, "aaa"); // the same claude, now on aaa
        }
        Ok(())
    });
    sync(&m, &dir);
    assert_eq!(read(&first), NEWER);
    assert_eq!(read(&second), OLDER);
    assert_eq!(
        parked(&s, "aaa.jsonl"),
        [PathBuf::from("profile/-home-user-app/aaa.jsonl")]
    );
}

#[test]
fn a_live_session_on_another_transcript_does_not_block_the_swap() {
    let (s, source, dir) = history_setup();
    let shared = collide(&s, &dir, "-home-user-app/aaa.jsonl", OLDER, NEWER);
    live_record(&source, "some-other-session");
    sync(&s.mgr(), &dir);
    assert_eq!(read(&shared), NEWER);
    assert_eq!(
        parked(&s, "aaa.jsonl"),
        [PathBuf::from("shared/-home-user-app/aaa.jsonl")]
    );
}

#[test]
fn a_diverged_memory_file_keeps_the_shared_copy() {
    let (s, _, dir) = history_setup();
    let rel = "-home-user-app/memory/MEMORY.md";
    let longer = "profile index\nwith\nmore\nlines\n";
    let shared = collide(&s, &dir, rel, "shared index\n", longer);
    write(
        dir.join("projects/-home-user-app/memory/note.md"),
        "only in the profile\n",
    );
    sync(&s.mgr(), &dir);
    assert_eq!(read(&shared), "shared index\n");
    assert_eq!(parked(&s, "MEMORY.md"), [Path::new("profile").join(rel)]);
    assert_eq!(parked_bodies(&s, "MEMORY.md"), [longer]);
    assert_eq!(
        read(shared.parent().unwrap().join("note.md")),
        "only in the profile\n"
    );
}

#[test]
fn copies_that_add_nothing_are_dropped_and_a_longer_one_never_is() {
    let (s, source, dir) = history_setup();
    let shared = collide(&s, &dir, "-home-user-app/aaa.jsonl", "main-a\n", "main-a\n");
    let m = s.mgr();
    sync(&m, &dir);
    assert_eq!(read(&shared), "main-a\n");
    assert_eq!(*m.last_merge_counts.borrow(), (0, 0, None));
    assert!(!conflicts(&s).exists());
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));

    let (s, _, dir) = history_setup();
    let shared = collide(&s, &dir, "-home-user-app/aaa.jsonl", "a\nb\nc\n", "a\nb\n");
    sync(&s.mgr(), &dir);
    assert_eq!(read(&shared), "a\nb\nc\n");
    assert!(!conflicts(&s).exists());

    // Issue #241: the shared copy was an old snapshot of the longer one.
    let (s, _, dir) = history_setup();
    let shared = collide(
        &s,
        &dir,
        "-home-user-app/aaa.jsonl",
        "a\nb\n",
        "a\nb\nc\nd\n",
    );
    sync(&s.mgr(), &dir);
    assert_eq!(read(&shared), "a\nb\nc\nd\n");
    assert_eq!(parked_bodies(&s, "aaa.jsonl"), ["a\nb\n"]);
}

#[test]
fn merge_refuses_a_dest_that_reaches_the_shared_tree() {
    let (s, source, dir) = history_setup();
    let m = s.mgr();
    symlink(source.join("projects"), dir.join("projects"));
    assert!(
        m.merge_history_into_source(&source.join("projects"), &dir.join("projects"))
            .is_err()
    );
    std::fs::remove_file(dir.join("projects")).unwrap();
    symlink(&source, dir.join("alias"));
    let dest = dir.join("alias/projects");
    assert!(!dest.is_symlink());
    assert!(
        m.merge_history_into_source(&source.join("projects"), &dest)
            .is_err()
    );
    assert_eq!(
        read(source.join("projects/-home-user-app/aaa.jsonl")),
        "main-a\n"
    );
    assert!(!conflicts(&s).exists());
}

#[test]
fn a_merge_cut_short_between_park_and_move_finishes_next_launch() {
    let (s, source, dir) = history_setup();
    let shared = collide(&s, &dir, "-home-user-app/aaa.jsonl", OLDER, NEWER);
    let mine = dir.join("projects/-home-user-app/aaa.jsonl");
    let m = s.mgr();
    let target = shared.clone();
    fail_at(&m, move |p| match p {
        Point::Move { dst, .. } if dst == target => Err(denied("no space left on device")),
        _ => Ok(()),
    });
    sync(&m, &dir);
    assert!(!shared.exists());
    assert_eq!(read(&mine), NEWER);
    assert!(!dir.join("projects").is_symlink());
    let out = s.stdout();
    let (_, quarantined, run_dir) = m.last_merge_counts.borrow().clone();
    let run_dir = run_dir.unwrap();
    assert_eq!(quarantined, 1);
    assert!(out.contains(&format!(
        "Kept 1 conflicting history file aside in {}",
        run_dir.display()
    )));
    assert_eq!(read(run_dir.join("shared/-home-user-app/aaa.jsonl")), OLDER);

    *m.hooks.faults.borrow_mut() = None;
    sync(&m, &dir);
    assert_eq!(read(&shared), NEWER);
    assert_eq!(parked_bodies(&s, "aaa.jsonl"), [OLDER]);
    assert_eq!(readlink(dir.join("projects")), source.join("projects"));
}

#[test]
fn conflicts_are_reported_once_with_their_count_and_directory() {
    let (s, _, dir) = history_setup();
    collide(
        &s,
        &dir,
        "-home-user-app/memory/MEMORY.md",
        "shared\n",
        "profile\n",
    );
    write(dir.join("projects/-home-user-app/aaa.jsonl"), "diverged\n");
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
    let m = s.mgr();
    sync(&m, &dir);
    let out = s.stdout();
    let (_, quarantined, run_dir) = m.last_merge_counts.borrow().clone();
    let run_dir = run_dir.unwrap();
    assert_eq!(quarantined, 2);
    assert_eq!(out.matches("conflicting history file").count(), 1);
    assert!(out.contains(&format!(
        "Kept 2 conflicting history files aside in {}",
        run_dir.display()
    )));
    assert!(
        run_dir
            .to_string_lossy()
            .ends_with(&*dir.file_name().unwrap().to_string_lossy())
    );
    let mut names: Vec<String> = rglob(&run_dir, "MEMORY.md")
        .into_iter()
        .chain(rglob(&run_dir, "aaa.jsonl"))
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["MEMORY.md", "aaa.jsonl"]);
}

#[test]
fn a_merge_that_fails_later_still_reports_what_it_parked() {
    let (s, _, dir) = history_setup();
    collide(&s, &dir, "-home-user-app/zzz.md", "shared\n", "profile z\n");
    collide(&s, &dir, "-home-user-app/aaa.md", "shared\n", "profile a\n");
    let m = s.mgr();
    fail_at(&m, |p| match p {
        Point::QuarantineBefore { rel } if rel.ends_with("aaa.md") => {
            Err(denied("cannot move the second file"))
        }
        _ => Ok(()),
    });
    sync(&m, &dir);
    let out = s.stdout();
    assert!(out.contains("merging the profile's existing history failed"));
    let (_, quarantined, run_dir) = m.last_merge_counts.borrow().clone();
    assert_eq!(quarantined, 1);
    assert!(out.contains(&format!(
        "Kept 1 conflicting history file aside in {}",
        run_dir.unwrap().display()
    )));
    assert_eq!(parked_bodies(&s, "zzz.md"), ["profile z\n"]);
    let mine = dir.join("projects/-home-user-app");
    assert!(!mine.join("zzz.md").exists());
    assert_eq!(read(mine.join("aaa.md")), "profile a\n");
}

#[test]
fn a_clean_merge_reports_no_conflicts() {
    let (s, _, dir) = history_setup();
    own_history(&dir);
    sync(&s.mgr(), &dir);
    assert!(!s.stdout().contains("conflicting"));
}

#[test]
fn a_deferral_is_explained_once_per_launch() {
    let (s, _, dir) = history_setup();
    std::fs::create_dir_all(dir.join("projects")).unwrap();
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
    let m = s.mgr();
    scans(&m, vec![blocker(63802, "live", "/tmp", 0)], 0);
    sync(&m, &dir);
    let out = s.stdout();
    assert_eq!(out.matches("keeps its own").count(), 1);
    assert_eq!(out.matches("63802").count(), 1);
    assert!(!dir.join("projects").is_symlink());
    assert!(!dir.join("history.jsonl").is_symlink());
}

#[test]
fn an_unreadable_record_is_not_reported_as_a_peer_migration() {
    let (s, _, dir) = history_setup();
    write(dir.join("projects/x.jsonl"), "mine\n");
    let m = s.mgr();
    scans(&m, vec![], 1);
    sync(&m, &dir);
    let out = s.stdout();
    assert!(out.contains("could not be read"));
    assert!(!out.contains("merging history"));
    assert_eq!(read(dir.join("projects/x.jsonl")), "mine\n");
}

#[test]
fn deferral_repeats_the_flag_where_settings_turn_sharing_off() {
    let (s, _, dir) = history_setup();
    s.turn_sharing("false");
    own_history(&dir);
    let m = s.mgr();
    scans(&m, vec![blocker(63802, "abc", "/tmp", 0)], 0);
    sync(&m, &dir);
    assert!(
        s.stdout()
            .contains("then relaunch:  cswap run 2 --share-history\n")
    );
}

// -- TestHistoryMergeNeverLooksThroughLinks ----------------------------------

#[test]
fn a_link_inside_projects_stops_the_merge() {
    for kind in ["dir", "file"] {
        let (s, source, dir) = history_setup();
        let own = own_history(&dir);
        let elsewhere = s.h.tmp.path().join("elsewhere");
        write(elsewhere.join("mine.jsonl"), "mine\n");
        if kind == "dir" {
            symlink(&elsewhere, dir.join("projects/linked"));
        } else {
            symlink(elsewhere.join("mine.jsonl"), own.join("link.jsonl"));
        }
        sync(&s.mgr(), &dir);
        assert_eq!(read(elsewhere.join("mine.jsonl")), "mine\n");
        assert_eq!(read(own.join("bbb.jsonl")), "profile-b\n", "nothing moved");
        assert!(!source.join("projects/linked").exists());
        assert!(!source.join("projects/-home-user-app/link.jsonl").exists());
        assert!(!dir.join("projects").is_symlink());
        assert!(
            s.stdout()
                .contains("merging the profile's existing history failed")
        );
    }
}

// -- TestShareHistoryIsTheDefault --------------------------------------------

fn is_linked(dir: &Path, shared: &Path) -> bool {
    HISTORY_ITEMS
        .iter()
        .all(|n| dir.join(n).is_symlink() && readlink(dir.join(n)) == shared.join(n))
}

fn give_own_history(dir: &Path) {
    own_history(dir);
    write(dir.join("history.jsonl"), "{\"p\": \"profile\"}\n");
}

/// `cswap run 2` up to the exec; the profile it launched into.
fn launch(s: &S, m: &SessionManager<'_>, share_history: Option<bool>) -> PathBuf {
    m.run(
        "2",
        &[],
        RunOptions {
            share_history,
            ..RunOptions::default()
        },
    )
    .unwrap();
    PathBuf::from(&s.launched().env[std::ffi::OsStr::new("CLAUDE_CONFIG_DIR")])
}

fn launcher(s: &S) -> SessionManager<'_> {
    let m = s.mgr();
    refresh_rotates(&m);
    m
}

#[test]
fn a_plain_run_shares_history() {
    let s = S::new();
    let m = launcher(&s);
    let dir = launch(&s, &m, None);
    assert!(is_linked(&dir, &s.source()));
}

#[test]
fn setting_it_off_keeps_history_in_the_profile() {
    let s = S::new();
    s.turn_sharing("false");
    let m = launcher(&s);
    let dir = launch(&s, &m, None);
    assert!(!dir.join("projects").exists());
    assert!(!dir.join("history.jsonl").exists());
    assert!(!s.source().join("projects").exists());
}

#[test]
fn the_flags_opt_one_launch_out_or_in() {
    let s = S::new();
    let m = launcher(&s);
    let dir = launch(&s, &m, Some(false));
    assert!(!dir.join("projects").exists());
    assert_eq!(launch(&s, &m, None), dir);
    assert!(is_linked(&dir, &s.source()));

    let s = S::new();
    s.turn_sharing("false");
    let m = launcher(&s);
    let dir = launch(&s, &m, Some(true));
    assert!(is_linked(&dir, &s.source()));
}

#[test]
fn setup_session_reads_the_default_too() {
    let s = S::new();
    let m = launcher(&s);
    let (dir, _, _) = m.setup_session("2", true, None).unwrap();
    assert!(is_linked(&dir, &s.source()));
    s.turn_sharing("false");
    m.setup_session("2", true, None).unwrap();
    assert!(!dir.join("projects").exists());
}

#[test]
fn first_plain_run_after_the_upgrade_merges_the_accounts_own_history() {
    let s = S::new();
    let m = launcher(&s);
    let dir = launch(&s, &m, Some(false));
    give_own_history(&dir);
    s.stdout();
    assert_eq!(launch(&s, &m, None), dir);
    let shared = s.source();
    assert_eq!(
        read(shared.join("projects/-home-user-app/bbb.jsonl")),
        "profile-b\n"
    );
    assert!(read(shared.join("history.jsonl")).contains("{\"p\": \"profile\"}"));
    assert!(is_linked(&dir, &shared));
    assert_eq!(s.stdout().matches(OPT_OUT).count(), 1);
    launch(&s, &m, None);
    assert!(!s.stdout().contains(OPT_OUT));
}

#[test]
fn default_login_account_gets_its_own_history_merged_too() {
    let s = S::new();
    let m = launcher(&s);
    let dir = launch(&s, &m, Some(false));
    give_own_history(&dir);
    let credentials = std::fs::read(dir.join(".credentials.json")).unwrap();
    s.make_default_login();
    s.stdout();
    m.run("2", &[], RunOptions::default()).unwrap();
    assert!(
        !s.launched()
            .env
            .contains_key(std::ffi::OsStr::new("CLAUDE_CONFIG_DIR"))
    );
    let shared = s.source();
    assert_eq!(
        read(shared.join("projects/-home-user-app/bbb.jsonl")),
        "profile-b\n"
    );
    assert!(read(shared.join("history.jsonl")).contains("{\"p\": \"profile\"}"));
    assert!(is_linked(&dir, &shared));
    let out = s.stdout();
    assert!(out.contains("already the active default login"));
    assert_eq!(out.matches(OPT_OUT).count(), 1);
    assert_eq!(
        std::fs::read(dir.join(".credentials.json")).unwrap(),
        credentials
    );
}

#[test]
fn fast_path_merge_touches_history_and_nothing_else() {
    let s = S::new();
    write(s.source().join("settings.json"), "{}");
    let m = launcher(&s);
    let dir = launch(&s, &m, Some(false));
    assert!(dir.join("settings.json").is_symlink());
    give_own_history(&dir);
    s.make_default_login();
    m.run(
        "2",
        &[],
        RunOptions {
            share: false,
            ..RunOptions::default()
        },
    )
    .unwrap();
    let shared = s.source();
    assert!(is_linked(&dir, &shared));
    assert_eq!(
        readlink(dir.join("settings.json")),
        shared.join("settings.json")
    );
    let mut items = manifest_items(&dir);
    items.sort();
    assert_eq!(items, ["history.jsonl", "projects", "settings.json"]);
}

#[test]
fn links_made_on_the_fast_path_are_undone_by_a_later_opt_out() {
    let s = S::new();
    let m = launcher(&s);
    let dir = launch(&s, &m, Some(false));
    give_own_history(&dir);
    s.make_default_login();
    m.run("2", &[], RunOptions::default()).unwrap();
    assert!(is_linked(&dir, &s.source()));
    std::fs::remove_file(s.home().join(".claude.json")).unwrap();
    assert_eq!(launch(&s, &m, Some(false)), dir);
    assert!(!dir.join("projects").exists());
    assert!(!dir.join("history.jsonl").exists());
    assert!(
        s.source()
            .join("projects/-home-user-app/bbb.jsonl")
            .exists()
    );
}

#[test]
fn fast_path_merge_waits_for_a_session_still_in_the_profile() {
    let s = S::new();
    let m = launcher(&s);
    let dir = launch(&s, &m, Some(false));
    give_own_history(&dir);
    s.make_default_login();
    make_live(&dir);
    s.stdout();
    m.run("2", &[], RunOptions::default()).unwrap();
    assert!(
        !s.launched()
            .env
            .contains_key(std::ffi::OsStr::new("CLAUDE_CONFIG_DIR"))
    );
    let out = s.stdout();
    assert_eq!(out.matches("keeps its own").count(), 1);
    assert!(out.contains("then relaunch:  cswap run 2\n"));
    assert_eq!(
        read(dir.join("projects/-home-user-app/bbb.jsonl")),
        "profile-b\n"
    );
    assert!(!s.source().join("projects/-home-user-app").exists());
}

#[test]
fn fast_path_launches_even_when_the_merge_cannot_run() {
    let s = S::new();
    let m = launcher(&s);
    let dir = launch(&s, &m, Some(false));
    give_own_history(&dir);
    s.make_default_login();
    *m.hooks.migration_lock.borrow_mut() = Some(Arc::new(|| Err(denied("read-only file system"))));
    let before = s.launch_count();
    m.run("2", &[], RunOptions::default()).unwrap();
    assert_eq!(s.launch_count(), before + 1);
    assert!(s.stdout().contains("could not be locked"));
    assert!(!dir.join("projects").is_symlink());
}

#[test]
fn a_partial_sync_leaves_the_rest_of_the_manifest_alone() {
    let (s, _, dir) = history_setup();
    let m = s.mgr();
    sync(&m, &dir);
    let before = manifest_items(&dir);
    m.sync_items(&dir, &[], &HISTORY_ITEMS);
    assert!(!dir.join("projects").exists());
    assert!(!dir.join("history.jsonl").exists());
    assert!(dir.join("settings.json").is_symlink());
    let mut want: Vec<String> = before
        .into_iter()
        .filter(|n| !HISTORY_ITEMS.contains(&n.as_str()))
        .collect();
    want.sort();
    let mut after = manifest_items(&dir);
    after.sort();
    assert_eq!(after, want);
}

#[test]
fn fast_path_never_creates_a_profile() {
    let s = S::new();
    s.make_default_login();
    let m = s.mgr();
    m.run("2", &[], RunOptions::default()).unwrap();
    assert!(!m.sessions_dir.exists());
    assert!(!s.source().join("projects").exists());
}

#[test]
fn who_is_told_about_the_default() {
    // Nothing of its own: told nothing.
    let (s, _, dir) = history_setup();
    sync(&s.mgr(), &dir);
    assert!(dir.join("projects").is_symlink());
    assert!(!s.stdout().contains(OPT_OUT));
    // A user who chose: told nothing either.
    for stored in ["true", "false"] {
        let (s, _, dir) = history_setup();
        s.turn_sharing(stored);
        give_own_history(&dir);
        sync(&s.mgr(), &dir);
        let out = s.stdout();
        assert!(out.contains("conversation history is now shared"));
        assert!(!out.contains(OPT_OUT));
    }
}
