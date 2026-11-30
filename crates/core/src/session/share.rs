//! Sharing `~/.claude` items into a profile: links (or copies), the manifest
//! of what cswap made, and what the launch says about it. Ports
//! `SessionManager._sync_sharing` through `_remove_managed`.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::manager::SessionManager;
use super::{
    DIR_ITEMS, HISTORY_ITEMS, MIGRATION_LOCK, SHARE_MANIFEST, SHARED_ITEMS, STAGED_LINK_SUFFIX,
    copy_tree, guard, mkdir_private,
};
use crate::fsutil::{self, WriteOptions, atomic_write_text, is_link, link_points_at};
use crate::locking::FileLock;
use crate::settings::explicit_share_history;
use crate::{Error, Platform, pyjson};

/// A take of the history-migration lock.
pub(crate) enum LockTake {
    Held(FileLock),
    /// Still held by a peer when the wait ran out.
    Busy,
}

impl SessionManager<'_> {
    /// Mirror shared items from `~/.claude` into the profile (or undo it).
    ///
    /// `share` governs [`SHARED_ITEMS`] and the `mcpServers` mirror;
    /// `share_history` governs [`HISTORY_ITEMS`]. Independent concerns, so
    /// `--no-share` alone gives a bare profile that still has the unified
    /// history. Idempotent; runs on every launch. Always sources from the
    /// default `~/.claude`, even when `CLAUDE_CONFIG_DIR` is set in the
    /// invoking environment. Lock-free on the reuse path: concurrent runs with
    /// different flags are last-writer-wins and heal on the next launch. The
    /// MCP mirror takes Claude Code's config lock, and only when it writes;
    /// merging a profile's own history takes [`MIGRATION_LOCK`].
    pub(crate) fn sync_sharing(&self, session_dir: &Path, share: bool, share_history: bool) {
        if !session_dir.is_dir() {
            return;
        }
        self.sync_mcp_servers(session_dir, share);
        let mut active: Vec<&str> = Vec::new();
        if share {
            active.extend(SHARED_ITEMS);
        }
        if share_history {
            active.extend(HISTORY_ITEMS);
        }
        let scope: Vec<&str> = SHARED_ITEMS.iter().chain(&HISTORY_ITEMS).copied().collect();
        self.sync_items(session_dir, &active, &scope);
    }

    /// Link (or copy) `active` into the profile; undo the others in `scope`.
    ///
    /// `scope` is what this call decides about. An entry in it that is not
    /// active is removed, and a managed entry outside it stays exactly as it
    /// is, on disk and in the manifest. The fast path passes the history items
    /// alone.
    pub(crate) fn sync_items(&self, session_dir: &Path, active: &[&str], scope: &[&str]) {
        // Reset per call: the history preparation accumulates into these.
        *self.last_merge_counts.borrow_mut() = (0, 0, None);
        self.deferral_reported.set(false);
        self.own_history_found.set(false);
        self.unlinkable_reported.set(false);
        let env = &self.sw.env;
        let source_root = env.home.join(".claude");
        let manifest_path = session_dir.join(SHARE_MANIFEST);
        let managed = read_manifest(&manifest_path);
        let out_of_scope: Vec<String> = managed
            .iter()
            .filter(|n| !scope.contains(&n.as_str()))
            .cloned()
            .collect();
        self.clear_staged_links(session_dir, &source_root, scope);

        // A flag turned off since the last launch: remove the links cswap made
        // for it, never plain files the user accumulated. For history items
        // that holds even when the manifest claims them: a stale manifest
        // (lock-free launches race) must never delete real history.
        for name in &managed {
            if scope.contains(&name.as_str()) && !active.contains(&name.as_str()) {
                let dest = session_dir.join(name);
                if HISTORY_ITEMS.contains(&name.as_str()) && dest.exists() && !is_link(&dest) {
                    continue;
                }
                self.remove_managed(&dest);
            }
        }
        if active.is_empty() && out_of_scope.is_empty() {
            if guard(env, &manifest_path).is_ok() {
                let _ = std::fs::remove_file(&manifest_path);
            }
            return;
        }

        let mut new_managed = out_of_scope;
        let is_managed = |name: &str| managed.iter().any(|m| m == name);

        for &name in active {
            let src = source_root.join(name);
            let dest = session_dir.join(name);
            let is_history = HISTORY_ITEMS.contains(&name);
            // Whether a link can be made here, decided before the history
            // merge, which must never move a profile's history into a tree
            // the profile then cannot be linked to.
            let linkable = self.can_link(name, session_dir, &source_root);

            // Link to the fully resolved target. When ~/.claude/<name> is
            // itself a symlink (a dotfiles setup), a link to the unresolved
            // path is a link to a link, and Claude Code's atomic settings
            // write, which resolves only one hop, renames its temp file over
            // the intermediate link, silently replacing it with a regular file
            // (anthropics/claude-code#78162).
            let link_target = resolved(&src);

            if is_history && !linkable {
                // History is shared by link or not at all. A link already here
                // keeps working (only making one takes the privilege).
                if is_link(&dest) && link_points_at(&dest, &link_target) {
                    new_managed.push(name.to_owned());
                    continue;
                }
                self.report_history_unlinkable(name);
                continue;
            }

            if is_history && !self.prepare_history_share(&src, &dest, session_dir) {
                continue;
            }

            if !src.exists() {
                // The source vanished (or never existed): prune our own entry.
                if is_managed(name) {
                    self.remove_managed(&dest);
                }
                continue;
            }

            if is_link(&dest) {
                let in_place = link_points_at(&dest, &link_target);
                let ours = in_place || is_managed(name) || link_points_at(&dest, &src);
                if !ours {
                    // A link cswap never made, leading elsewhere: the user's
                    // own redirect, left alone like a directory of their own.
                    self.dimmed(&format!(
                        "Not sharing {name}: the session profile already has its own link."
                    ));
                    continue;
                }
                if in_place {
                    // Ours, or made by hand to the same place: adopted.
                    new_managed.push(name.to_owned());
                    continue;
                }
                // Ours, but pointing elsewhere (the intermediate symlink of a
                // dotfiles setup, or a ~/.claude that moved): remade below.
                if self.remove_link(&dest).is_err() {
                    continue;
                }
            } else if dest.exists() && !is_managed(name) {
                // User data in the profile: never touched.
                self.dimmed(&format!(
                    "Not sharing {name}: the session profile already has its own copy."
                ));
                continue;
            }

            let shared = (|| -> io::Result<()> {
                if dest.exists() {
                    self.remove_managed(&dest);
                }
                if !linkable {
                    return copy_tree(env, &src, &dest);
                }
                match self.make_link(&link_target, &dest) {
                    Ok(()) => Ok(()),
                    // History is shared by link or not at all.
                    Err(e) if is_history => Err(e),
                    Err(e) => {
                        // The probe said yes and the link still failed (a
                        // target the volume will not link to, say). The copy
                        // of old, refreshed on every launch, beats nothing.
                        log::warn!(
                            "Could not link {name} into the session ({e}); copying it instead."
                        );
                        copy_tree(env, &src, &dest)
                    }
                }
            })();
            if let Err(e) = shared {
                log::warn!("Failed to share {name} into session: {e}");
                continue;
            }
            new_managed.push(name.to_owned());
        }

        self.write_manifest(&manifest_path, &new_managed);
        self.report_quarantine();
        self.report_sharing_is_the_default();
    }

    /// Remove a staging link an interrupted launch left behind.
    ///
    /// The migration makes the link that will replace a profile's history
    /// under a staging name first and renames it into place last; a launch
    /// killed in between leaves it, and nothing else looks at that name. It is
    /// a link and holds nothing, but a peer may be mid-migration with its own
    /// staging link live, so the migration lock is taken here too, briefly: a
    /// busy lock leaves the link for the next launch. Only a link is removed.
    fn clear_staged_links(&self, session_dir: &Path, source_root: &Path, scope: &[&str]) {
        let leftovers: Vec<PathBuf> = HISTORY_ITEMS
            .iter()
            .filter(|n| scope.contains(n))
            .map(|n| session_dir.join(format!("{n}{STAGED_LINK_SUFFIX}")))
            .collect();
        if !leftovers.iter().any(|p| is_link(p)) {
            return;
        }
        let result = (|| -> crate::Result<()> {
            mkdir_private(&self.sw.env, source_root)?;
            match self.take_migration_lock(
                &source_root.join(MIGRATION_LOCK),
                self.timeouts.staged_cleanup,
            )? {
                LockTake::Busy => Err(Error::Lock(
                    "Failed to acquire lock - another instance may be running".into(),
                )),
                LockTake::Held(_lock) => {
                    for staged in &leftovers {
                        if is_link(staged) {
                            self.remove_link(staged)?;
                            log::info!(
                                "Removed the staging link an interrupted launch left at {}",
                                staged.display()
                            );
                        }
                    }
                    Ok(())
                }
            }
        })();
        if let Err(e) = result {
            log::warn!(
                "Could not clear a staging link in {}: {e}",
                session_dir.display()
            );
        }
    }

    /// Take the history-migration lock at `path`.
    pub(crate) fn take_migration_lock(
        &self,
        path: &Path,
        timeout: std::time::Duration,
    ) -> crate::Result<LockTake> {
        #[cfg(test)]
        if let Some(hook) = self.hooks.migration_lock.borrow().clone() {
            match hook() {
                Ok(true) => {}
                Ok(false) => return Ok(LockTake::Busy),
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(match FileLock::acquire(&self.sw.env, path, timeout)? {
            Some(lock) => LockTake::Held(lock),
            None => LockTake::Busy,
        })
    }

    /// Whether `name` can be shared into `session_dir` by link.
    ///
    /// Always off Windows. On Windows a directory takes a junction (no
    /// privilege, but a volume with reparse points), a file a symlink
    /// (Developer Mode or an elevated terminal). Both are probed once per
    /// process in the profile directory itself, so the answer holds for the
    /// link made a moment later. A probe is still not the link: callers keep
    /// a copy fallback and a link-before-merge order.
    pub(crate) fn can_link(&self, name: &str, session_dir: &Path, source_root: &Path) -> bool {
        if self.sw.env.platform != Platform::Windows {
            return true;
        }
        if DIR_ITEMS.contains(&name) {
            #[cfg(test)]
            if let Some(answer) = self.hooks.can_junction.get() {
                return answer;
            }
            return fsutil::can_junction(session_dir, Some(source_root));
        }
        self.can_symlink(session_dir)
    }

    pub(crate) fn can_symlink(&self, dir: &Path) -> bool {
        #[cfg(test)]
        if let Some(answer) = self.hooks.can_symlink.get() {
            return answer;
        }
        fsutil::can_symlink(dir)
    }

    /// Put the link for `target` at `dest`: a symlink, except that a
    /// directory on Windows gets a junction.
    pub(crate) fn make_link(&self, target: &Path, dest: &Path) -> io::Result<()> {
        guard(&self.sw.env, dest)?;
        #[cfg(test)]
        self.hooks
            .fault(super::tests::kit::Point::MakeLink { target, dest })?;
        if self.sw.env.platform == Platform::Windows && target.is_dir() {
            #[cfg(test)]
            self.hooks
                .fault(super::tests::kit::Point::MakeDirLink { target, dest })?;
            return fsutil::make_dir_link(target, dest);
        }
        #[cfg(unix)]
        return std::os::unix::fs::symlink(target, dest);
        #[cfg(windows)]
        return if target.is_dir() {
            std::os::windows::fs::symlink_dir(target, dest)
        } else {
            std::os::windows::fs::symlink_file(target, dest)
        };
    }

    /// Remove a symlink or junction itself, never what it leads to.
    pub(crate) fn remove_link(&self, link: &Path) -> io::Result<()> {
        guard(&self.sw.env, link)?;
        #[cfg(test)]
        self.hooks
            .fault(super::tests::kit::Point::RemoveLink { link })?;
        fsutil::remove_link(link)
    }

    /// Say that `name` stays the account's own: no link can be made here.
    ///
    /// The common case is Windows without Developer Mode: `projects/` is
    /// shared through a junction, but a file can only be linked with a
    /// symlink, and a copy of `history.jsonl` would fork the prompt history.
    /// Printed once per launch, as a warning when sharing was asked for (the
    /// flag, or the setting written by hand) and dimmed when only the default
    /// could not be applied; the log gets every item.
    fn report_history_unlinkable(&self, name: &str) {
        log::warn!(
            "share-history: {name} cannot be linked in this profile (Windows without a symlink \
             privilege); the account keeps its own."
        );
        if self.unlinkable_reported.get() {
            return;
        }
        self.unlinkable_reported.set(true);
        let asked = self.share_history_asked.get()
            || explicit_share_history(&self.sw.backup_dir) == Some(true);
        let line = format!("share-history: {name} stays per-account on this Windows machine.");
        if asked {
            self.warning(&line);
        } else {
            self.dimmed(&line);
        }
        if DIR_ITEMS.contains(&name) {
            self.dimmed(
                "   A directory junction could not be made in the profile folder (not an NTFS \
                 volume?) — see the log.",
            );
        } else {
            self.dimmed(
                "   Windows lets cswap link a file only with Developer Mode on (Settings > \
                 System > For developers) or in an elevated terminal. Conversations (projects/) \
                 are shared through a junction, which needs neither.",
            );
        }
    }

    /// The `cswap run` that shares history next time, as the user would type
    /// it: the flag only where their settings turn sharing off.
    pub(crate) fn sharing_relaunch_command(&self, slot: &str) -> String {
        if crate::settings::load_run_settings(&self.sw.backup_dir).share_history {
            format!("cswap run {slot}")
        } else {
            format!("cswap run {slot} --share-history")
        }
    }

    /// Name the opt-out when the default reaches history a profile holds.
    ///
    /// One line, only for a user who never chose (with `run.shareHistory` in
    /// the file either way there is nothing to tell). It goes quiet by itself:
    /// once the profile is linked there is no history of its own to meet.
    fn report_sharing_is_the_default(&self) {
        if !self.own_history_found.get() {
            return;
        }
        if explicit_share_history(&self.sw.backup_dir).is_some() {
            return;
        }
        self.dimmed(
            "Chat history is shared between accounts by default now (turn off: cswap config set \
             run.shareHistory false).",
        );
    }

    /// Say where a merge parked the copies it did not keep: one line per
    /// launch, after both history items, and after a merge that failed
    /// halfway too (what it parked before failing is still parked).
    fn report_quarantine(&self) {
        let (_, quarantined, run_dir) = self.last_merge_counts.borrow().clone();
        let Some(run_dir) = run_dir.filter(|_| quarantined > 0) else {
            return;
        };
        let noun = if quarantined == 1 { "file" } else { "files" };
        self.dimmed(&format!(
            "Kept {quarantined} conflicting history {noun} aside in {} — nothing was deleted.",
            run_dir.display()
        ));
        log::warn!(
            "History merge kept {quarantined} conflicting {noun} in {}",
            run_dir.display()
        );
    }

    /// Write the manifest, best effort: a failed manifest must not fail a
    /// launch. `mode` is informational (nothing reads it back) and says how
    /// files are shared: by symlink, or (Windows without the privilege) by
    /// copy. Directories are links everywhere.
    pub(crate) fn write_manifest(&self, manifest_path: &Path, items: &[String]) {
        let mode = if self.sw.env.platform != Platform::Windows
            || self.can_symlink(manifest_path.parent().unwrap_or(Path::new(".")))
        {
            "symlink"
        } else {
            "copy"
        };
        let payload = pyjson::dumps_indent2(&json!({"items": items, "mode": mode}));
        let _ = atomic_write_text(
            &self.sw.env,
            manifest_path,
            &payload,
            WriteOptions::default(),
        );
    }

    /// Remove a cswap-made share entry (link or copy), never user data beyond
    /// it: callers guarantee `dest` is manifest-listed or a link.
    pub(crate) fn remove_managed(&self, dest: &Path) {
        if guard(&self.sw.env, dest).is_err() {
            return;
        }
        if is_link(dest) {
            let _ = self.remove_link(dest);
        } else if dest.is_file() {
            let _ = std::fs::remove_file(dest);
        } else if dest.is_dir() {
            let _ = std::fs::remove_dir_all(dest);
        }
    }
}

/// The names in a manifest that cswap could have created; anything else is
/// ignored, and an unreadable manifest lists nothing.
pub(crate) fn read_manifest(manifest_path: &Path) -> Vec<String> {
    let Some(data) = super::load_json_object(manifest_path) else {
        return Vec::new();
    };
    let Some(Value::Array(items)) = data.get("items") else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .filter(|i| SHARED_ITEMS.contains(i) || HISTORY_ITEMS.contains(i))
        .map(str::to_owned)
        .collect()
}

/// `src.resolve()` when `src` is a symlink, else `src` itself.
pub(crate) fn resolved(src: &Path) -> PathBuf {
    if src.is_symlink() {
        std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf())
    } else {
        src.to_path_buf()
    }
}
