//! Merging a profile's own history into `~/.claude` so it can be linked.
//! Ports `SessionManager._prepare_history_share` through
//! `_merge_history_into_source`.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::manager::SessionManager;
use super::share::{LockTake, resolved};
use super::{
    MIGRATION_LOCK, QUARANTINE_DIRNAME, STAGED_LINK_SUFFIX, adds_nothing, guard, history_tree,
    mkdir_private, move_path, profile_copy_wins, split_lines, touch_private,
};
use crate::fsutil::{is_link, replace_with_retry};
use crate::process_detection::ClaudeSession;

/// `(moved, quarantined, run_dir)` of one merge.
pub(crate) type MergeCounts = (usize, usize, Option<PathBuf>);

impl SessionManager<'_> {
    /// Make a history item linkable; `false` skips it this launch.
    ///
    /// The two ways a history item differs from a plain shared item: the
    /// profile may already hold real history that must survive (merged into
    /// `~/.claude`, never discarded, even when the manifest claims the entry),
    /// and the share source may not exist yet on a fresh install (created
    /// empty so there is something to link).
    ///
    /// A merge runs under [`MIGRATION_LOCK`] with everything it depends on:
    /// the path and liveness checks are read again inside the lock, and the
    /// link is installed before it is released. A profile with nothing to
    /// merge never takes it.
    pub(crate) fn prepare_history_share(
        &self,
        src: &Path,
        dest: &Path,
        session_dir: &Path,
    ) -> bool {
        if dest.exists() && !is_link(dest) {
            // Real per-account history: the profile kept its own while
            // sharing was off.
            self.own_history_found.set(true);
            // Merging moves files out from under any claude still running in
            // this profile. This first look is a cheap early out (a profile
            // that is always busy should not queue on the lock every launch);
            // the look that counts is taken under the lock.
            if !self.quiescent(session_dir) {
                self.report_deferral(session_dir, dest, false);
                return false;
            }
            let parent = src.parent().unwrap_or(src);
            // The lock sits beside the shared history, so that directory must
            // exist first, with Claude Code's own mode.
            let taken = mkdir_private(&self.sw.env, parent)
                .map_err(crate::Error::Io)
                .and_then(|()| {
                    self.take_migration_lock(
                        &parent.join(MIGRATION_LOCK),
                        self.timeouts.migration_lock,
                    )
                });
            match taken {
                Ok(LockTake::Held(lock)) => {
                    #[cfg(test)]
                    if let Some(hook) = self.hooks.lock_held.borrow().clone() {
                        hook();
                    }
                    let merged = self.migrate_under_lock(src, dest, session_dir);
                    #[cfg(test)]
                    if let Some(hook) = self.hooks.lock_release.borrow().clone() {
                        hook();
                    }
                    drop(lock);
                    if !merged {
                        return false;
                    }
                }
                Ok(LockTake::Busy) => {
                    // A peer is still merging: "still busy", not "broken", so
                    // this degrades like every other deferral.
                    self.report_deferral(session_dir, dest, true);
                    return false;
                }
                Err(e) => {
                    // The lock file could not be created or opened (a
                    // read-only ~/.claude, say). No lock, no safe merge, and a
                    // history problem must not cost the launch.
                    log::warn!(
                        "Could not lock {} to merge {}: {e}",
                        parent.display(),
                        file_name(dest)
                    );
                    self.dimmed(&format!(
                        "Not sharing {}: the shared history could not be locked (see log).",
                        file_name(dest)
                    ));
                    return false;
                }
            }
        }
        self.seed_history_source(src, dest)
    }

    /// Create an empty share target when `~/.claude` has none yet, with
    /// Claude Code's own modes (0600 file, 0700 directories): a mode applies
    /// only at creation, so a loose seed would stay world-readable.
    fn seed_history_source(&self, src: &Path, dest: &Path) -> bool {
        if src.exists() {
            return true;
        }
        let seeded = if file_name(dest).ends_with(".jsonl") {
            let parent = src.parent().unwrap_or(src);
            guard(&self.sw.env, parent)
                .and_then(|()| std::fs::create_dir_all(parent))
                .and_then(|()| touch_private(&self.sw.env, src))
        } else {
            mkdir_private(&self.sw.env, src)
        };
        if let Err(e) = seeded {
            log::warn!("Could not create {}: {e}", src.display());
            return false;
        }
        true
    }

    /// Merge the profile's history into `src` and link it, as one step.
    ///
    /// Runs with [`MIGRATION_LOCK`] held. The lock is keyed on the shared
    /// destination (it is a file in it) because that is what two migrations
    /// contend for: with a lock per profile or per store, two different
    /// profiles can each find a shared path missing and the second move lands
    /// on the first. It is its own file, so it cannot deadlock against the
    /// bootstrap's account lock, still held across this call on some paths.
    ///
    /// Nothing decided before the wait is trusted: the peer we queued behind
    /// may have merged this item (`dest` is gone) or linked it (walking a link
    /// would file every shared transcript against itself), or a claude may
    /// have started in the profile. Each is read again here.
    ///
    /// The link goes in before the lock is released, so no peer finds the
    /// profile with its history moved out and nothing linked. And it is made
    /// before the merge, under a staging name beside the history, and renamed
    /// into place after: a link that cannot be made is found out while the
    /// history is still exactly where it was.
    fn migrate_under_lock(&self, src: &Path, dest: &Path, session_dir: &Path) -> bool {
        if !dest.exists() || is_link(dest) {
            return true; // a peer finished this item; the generic loop links
        }
        if !self.quiescent(session_dir) {
            self.report_deferral(session_dir, dest, false);
            return false;
        }
        let name = file_name(dest);
        if !self.seed_history_source(src, dest) {
            self.dimmed(&format!(
                "Not sharing {name}: {} could not be created (see log).",
                src.display()
            ));
            return false;
        }
        // The same target the generic loop links to.
        let link_target = resolved(src);
        let staged = dest.with_file_name(format!("{name}{STAGED_LINK_SUFFIX}"));
        let staged_made = (|| -> io::Result<()> {
            if is_link(&staged) {
                self.remove_link(&staged)?; // left by an interrupted launch
            } else if staged.exists() {
                return Err(io::Error::other(format!(
                    "{} exists and is not a link",
                    staged.display()
                )));
            }
            self.make_link(&link_target, &staged)
        })();
        if let Err(e) = staged_made {
            log::warn!("Could not link {name} into the session: {e}");
            self.dimmed(&format!(
                "Not sharing {name}: it could not be linked here (see log) — the account keeps \
                 its own."
            ));
            return false;
        }
        if let Err(e) = self.merge_history_into_source(src, dest) {
            // Includes byte-corrupt history: "nothing readable to merge", and
            // losing a launch to a stray byte would strand every account
            // that has not migrated yet.
            self.discard_staged_link(&staged);
            log::warn!("Could not merge {name} into {}: {e}", src.display());
            self.dimmed(&format!(
                "Not sharing {name}: merging the profile's existing history failed (see log)."
            ));
            return false;
        }
        // The merge emptied and removed `dest`; the link slides into its place
        // by rename, which moves the link, not its target.
        if let Err(rename_error) = self.replace(&staged, dest) {
            // The link beside it stands, so making one is possible here; the
            // rename failed (a hold on the directory, say). One more try,
            // made at `dest` directly.
            if let Err(e) = self.make_link(&link_target, dest) {
                self.discard_staged_link(&staged);
                log::warn!("Failed to share {name} into session: {rename_error}; then {e}");
                self.dimmed(&format!(
                    "Merged the profile's existing {name} into {}, but linking it back failed \
                     (see log) — retrying on the next launch.",
                    src.display()
                ));
                return false;
            }
            self.discard_staged_link(&staged);
        }
        self.dimmed(&format!(
            "Merged the profile's existing {name} into {} — conversation history is now shared.",
            src.display()
        ));
        true
    }

    fn replace(&self, src: &Path, dst: &Path) -> io::Result<()> {
        guard(&self.sw.env, dst)?;
        #[cfg(test)]
        self.hooks
            .fault(super::tests::kit::Point::Replace { src, dst })?;
        replace_with_retry(src, dst)
    }

    fn move_file(&self, src: &Path, dst: &Path) -> io::Result<()> {
        #[cfg(test)]
        self.hooks
            .fault(super::tests::kit::Point::Move { src, dst })?;
        move_path(&self.sw.env, src, dst)
    }

    /// Best effort: a staging link that will not be used must not linger.
    fn discard_staged_link(&self, staged: &Path) {
        if let Err(e) = self.remove_link(staged) {
            log::warn!("Could not remove {}: {e}", staged.display());
        }
    }

    /// Explain a skipped migration loudly enough to be noticed: once per
    /// launch (both history items defer for the same reason), as a warning
    /// plus the blocking sessions and the command to relaunch with.
    ///
    /// `lock_busy` is the one deferral that has nothing to do with this
    /// profile's own sessions: a peer launch held [`MIGRATION_LOCK`] past the
    /// timeout, merging some profile's history into the same shared tree.
    pub(crate) fn report_deferral(&self, session_dir: &Path, dest: &Path, lock_busy: bool) {
        let account = file_name(session_dir);
        let slot = account.split('-').next().unwrap_or_default().to_owned();
        let mut blockers: Vec<ClaudeSession> = Vec::new();
        let why = if lock_busy {
            "the migration lock is held by a peer process".to_owned()
        } else {
            blockers = self.scan(session_dir).0;
            if blockers.is_empty() {
                "a session record could not be read".to_owned()
            } else {
                format!(
                    "{} live session(s): {}",
                    blockers.len(),
                    blockers
                        .iter()
                        .map(|b| format!("pid {} ({})", b.pid, b.cwd))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        };
        let name = file_name(dest);
        log::warn!("History migration of {name} deferred for {account}: {why}");
        if self.deferral_reported.get() {
            return;
        }
        self.deferral_reported.set(true);
        self.warning(&format!(
            "share-history: {account} keeps its own {name} for now."
        ));
        let retry = self.sharing_relaunch_command(&slot);
        if lock_busy {
            self.dimmed("   Another cswap launch is merging history into ~/.claude right now.");
            self.dimmed(&format!("   Once it finishes, relaunch:  {retry}"));
        } else if !blockers.is_empty() {
            for live in &blockers {
                self.dimmed(&format!(
                    "   pid {}  {}  (since {})",
                    live.pid,
                    live.cwd,
                    local_minute(live.started_at)
                ));
            }
            self.dimmed(
                "   Sessions started here will not appear in `claude --resume` under other \
                 accounts.",
            );
            self.dimmed(&format!("   Close them, then relaunch:  {retry}"));
        } else {
            // Not quiescent, yet nobody to name: a record could not be read,
            // and "cannot tell" is never treated as "nobody there".
            self.dimmed(
                "   A session record in this profile could not be read, so it may still be in \
                 use.",
            );
            self.dimmed(&format!(
                "   Close anything using it, then relaunch:  {retry}"
            ));
        }
    }

    /// Add one merge's counts to this launch's total (up to two merges per
    /// launch; the first quarantine directory is kept).
    fn note_merge_progress(&self, moved: usize, quarantined: usize, run_dir: Option<PathBuf>) {
        let mut counts = self.last_merge_counts.borrow_mut();
        counts.0 += moved;
        counts.1 += quarantined;
        if counts.2.is_none() {
            counts.2 = run_dir;
        }
    }

    /// Ids of the sessions that appear to be writing the shared history, and
    /// whether that answer can be trusted.
    ///
    /// A claude on the default login writes the shared history directly, and
    /// one in a linked profile writes it through the link, so the shared root
    /// and every profile of THIS store are read. Untrusted (`false`) when a
    /// record could not be read or a live session names no transcript: the
    /// caller then treats every shared file as in use.
    ///
    /// Best effort: the `sessionId` Claude Code keeps in `sessions/<pid>.json`
    /// follows `--resume` and `/clear` (read from the 2.1.319 bundle), but it
    /// is rewritten in the background and a failed rewrite is only logged.
    /// Not seen at all: a process that registers no record (a teammate or
    /// subagent process), and a session in a profile of ANOTHER cswap store
    /// sharing this `~/.claude`. A transcript such a session is writing can be
    /// replaced by a later profile copy; the copy it was writing is then in
    /// the quarantine, not gone.
    fn shared_side_sessions(&self, shared_root: &Path) -> (HashSet<String>, bool) {
        let mut roots = vec![shared_root.to_path_buf()];
        match std::fs::read_dir(&self.sessions_dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        roots.push(p);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return (HashSet::new(), false),
        }
        let mut ids = HashSet::new();
        let mut complete = true;
        for root in roots {
            let (sessions, unreadable) = self.scan(&root);
            if unreadable > 0 {
                complete = false;
            }
            for live in sessions {
                if live.session_id.is_empty() {
                    complete = false;
                } else {
                    ids.insert(live.session_id);
                }
            }
        }
        (ids, complete)
    }

    /// Whether a live session appears to be writing the shared `rel`. Read
    /// fresh on every call: a session can `/resume` another conversation while
    /// the merge is busy with other files.
    fn shared_copy_in_use(&self, shared_root: &Path, rel: &Path) -> bool {
        let (live_ids, known) = self.shared_side_sessions(shared_root);
        if !known {
            return true;
        }
        // `<slug>/<id>.jsonl` is a session's transcript and `<slug>/<id>/`
        // holds its subagents: the id is a path component either way.
        let mut names: Vec<String> = rel
            .parent()
            .map(|p| {
                p.components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let leaf = file_name(rel);
        names.push(leaf.strip_suffix(".jsonl").unwrap_or(&leaf).to_owned());
        names.iter().any(|n| live_ids.contains(n))
    }

    /// Move a losing copy under `run_dir/side/rel`, never over an existing
    /// file. `side` (`"shared"` or `"profile"`) says which tree the loser came
    /// from: both sides otherwise land at the same relative path.
    pub(crate) fn quarantine(
        &self,
        path: &Path,
        rel: &Path,
        run_dir: &Path,
        side: &str,
    ) -> io::Result<PathBuf> {
        #[cfg(test)]
        self.hooks
            .fault(super::tests::kit::Point::QuarantineBefore { rel })?;
        let mut dest = run_dir.join(side).join(rel);
        mkdir_private(&self.sw.env, dest.parent().unwrap_or(run_dir))?;
        if dest.exists() {
            let stem = dest
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let suffix = dest
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            let mut counter = 2;
            loop {
                let candidate = dest.with_file_name(format!("{stem}.{counter}{suffix}"));
                if !candidate.exists() {
                    dest = candidate;
                    break;
                }
                counter += 1;
            }
        }
        self.move_file(path, &dest)?;
        log::info!("Quarantined colliding history file to {}", dest.display());
        #[cfg(test)]
        self.hooks
            .fault(super::tests::kit::Point::QuarantineAfter { rel })?;
        Ok(dest)
    }

    /// Move the profile's own history at `dest` into `src`.
    ///
    /// Directories merge file by file, and a name collision does NOT mean the
    /// same content: stable names (`memory/MEMORY.md`) diverge between
    /// accounts, and a transcript that straddled an un-share exists in both
    /// trees under one UUID. Neither side's copy is deleted unless the other
    /// holds every byte of it:
    ///
    /// - The shared copy already contains the profile's (identical, or it
    ///   continues it): the profile's is a true duplicate and is dropped.
    /// - A transcript whose profile copy is the later one replaces the shared
    ///   copy, which is parked, unless a live session appears to be writing
    ///   that shared copy (best effort, see `shared_side_sessions`).
    /// - Everything else keeps the shared copy and parks the profile's. That
    ///   covers every non-transcript file: nothing ties a `MEMORY.md` to one
    ///   session, so it can never be shown to be idle.
    ///
    /// `history.jsonl` merges by appending the lines not already present.
    /// `dest` is removed once empty; any failure (including non-UTF-8 history)
    /// propagates and leaves the remaining files for the next try. Returns
    /// `(moved, quarantined, run_dir)`: a collision the profile copy wins
    /// counts in both. The same counts are added to the launch's total however
    /// the walk ends, so a merge that fails halfway still reports what it
    /// parked.
    pub(crate) fn merge_history_into_source(
        &self,
        src: &Path,
        dest: &Path,
    ) -> io::Result<MergeCounts> {
        // Never merge the shared history into itself: a `dest` that is a link,
        // or that reaches `src` another way, collides every shared file with
        // itself. Checked by the caller under the lock too; being wrong costs
        // the whole shared history.
        if is_link(dest) || (src.exists() && same_file(src, dest)?) {
            return Err(io::Error::other(format!(
                "{} is the shared history, not the profile's own",
                dest.display()
            )));
        }
        let env = &self.sw.env;
        let mut run_dir: Option<PathBuf> = None;
        let mut moved = 0;
        let mut quarantined = 0;

        if dest.is_dir() {
            mkdir_private(env, src)?;
            let profile_name = dest.parent().map(file_name).unwrap_or_default();
            let walked = (|| -> io::Result<()> {
                for path in history_tree(dest)? {
                    let rel = path
                        .strip_prefix(dest)
                        .map_err(io::Error::other)?
                        .to_path_buf();
                    let target = src.join(&rel);
                    if path.is_dir() {
                        guard(env, &path)?;
                        std::fs::remove_dir(&path)?; // children moved already (deepest first)
                        continue;
                    }
                    if target.exists() {
                        if adds_nothing(&target, &path) {
                            guard(env, &path)?;
                            std::fs::remove_file(&path)?;
                            continue;
                        }
                        let root = self.quarantine_root(&mut run_dir, &profile_name)?;
                        let shared_root = src.parent().unwrap_or(src);
                        if path.extension().is_some_and(|e| e == "jsonl")
                            && target.is_file()
                            && profile_copy_wins(&target, &path)
                            && !self.shared_copy_in_use(shared_root, &rel)
                        {
                            // Park the incumbent first: a crash between the
                            // two leaves the shared path empty, and the next
                            // run moves the profile copy in cleanly. Counted
                            // as parked right away: if the move fails, this is
                            // the copy the user has to be pointed at.
                            self.quarantine(&target, &rel, &root, "shared")?;
                            quarantined += 1;
                            mkdir_private(env, target.parent().unwrap_or(src))?;
                            self.move_file(&path, &target)?;
                            moved += 1;
                        } else {
                            self.quarantine(&path, &rel, &root, "profile")?;
                            quarantined += 1;
                        }
                        continue;
                    }
                    mkdir_private(env, target.parent().unwrap_or(src))?;
                    self.move_file(&path, &target)?;
                    moved += 1;
                }
                Ok(())
            })();
            self.note_merge_progress(moved, quarantined, run_dir.clone());
            walked?;
            guard(env, dest)?;
            std::fs::remove_dir(dest)?;
        } else {
            let existing_text = if src.exists() {
                std::fs::read_to_string(src)?
            } else {
                String::new()
            };
            let existing: HashSet<&str> = split_lines(&existing_text).into_iter().collect();
            let profile_text = std::fs::read_to_string(dest)?;
            let lines: Vec<&str> = split_lines(&profile_text)
                .into_iter()
                .filter(|l| !l.is_empty() && !existing.contains(l))
                .collect();
            if !lines.is_empty() {
                let parent = src.parent().unwrap_or(src);
                guard(env, parent)?;
                std::fs::create_dir_all(parent)?;
                if !src.exists() {
                    touch_private(env, src)?; // Claude Code's history mode
                }
                // A history.jsonl torn by a crashed append ends mid-line, and
                // appending onto it would weld that tail to the first merged
                // entry, with no second copy once dest is removed below.
                let torn = !existing_text.is_empty() && !existing_text.ends_with('\n');
                guard(env, src)?;
                let mut f = std::fs::OpenOptions::new().append(true).open(src)?;
                let mut text = String::from(if torn { "\n" } else { "" });
                text.push_str(&lines.join("\n"));
                text.push('\n');
                f.write_all(text.as_bytes())?;
            }
            guard(env, dest)?;
            std::fs::remove_file(dest)?;
        }
        Ok((moved, quarantined, run_dir))
    }

    /// The merge's quarantine directory, made on first use: stamped per merge
    /// and named for the profile, since several profiles migrate on one day
    /// and "profile" alone does not say whose `MEMORY.md` a parked copy is.
    fn quarantine_root(&self, run_dir: &mut Option<PathBuf>, profile: &str) -> io::Result<PathBuf> {
        if let Some(dir) = run_dir {
            return Ok(dir.clone());
        }
        let now: chrono::DateTime<chrono::Utc> = self.sw.env.clock.now().into();
        let dir = self
            .sw
            .backup_dir
            .join(QUARANTINE_DIRNAME)
            .join(format!("{}-{profile}", now.format("%Y-%m-%dT%H-%M-%S")));
        mkdir_private(&self.sw.env, &dir)?;
        *run_dir = Some(dir.clone());
        Ok(dir)
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `os.path.samefile`.
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    Ok(std::fs::canonicalize(a)? == std::fs::canonicalize(b)?)
}

/// Epoch milliseconds as local `YYYY-MM-DD HH:MM`.
fn local_minute(started_at_ms: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(started_at_ms) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
            t.format("%Y-%m-%d %H:%M").to_string()
        }
        chrono::LocalResult::None => String::new(),
    }
}
