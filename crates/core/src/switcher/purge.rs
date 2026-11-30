//! `cswap purge`: remove everything cswap stored. Ports
//! `_quarantined_history_files` and `purge`.

use std::path::Path;

use super::{KEYRING_SERVICE, Switcher};
use crate::credentials::SECURITY_SERVICE;
use crate::paths::legacy_backup_root;
use crate::session::{QUARANTINE_DIRNAME, delete_macos_keychain_entry, scan_live_sessions};
use crate::{Error, Platform, Result};

/// Every file under `root`, counted; an unreadable directory counts as none
/// of what it holds.
fn count_files(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => count_files(&e.path()),
            Ok(t) if t.is_file() => 1,
            _ => 0,
        })
        .sum()
}

impl Switcher {
    /// How many collided transcripts are parked under the backup dir. Only
    /// counted for purge's confirmation, so a full walk is fine: the tree
    /// holds one file per collision a migration hit.
    pub fn quarantined_history_files(&self) -> usize {
        let root = self.backup_dir.join(QUARANTINE_DIRNAME);
        if !root.is_dir() {
            return 0;
        }
        count_files(&root)
    }

    /// Remove all traces of cswap: every stored account credential (`.enc`
    /// files; on macOS also the Keychain items, and a best-effort sweep of
    /// items the legacy `keyring` library left behind), session profiles and
    /// their Keychain items, the backup directory, and a stale legacy
    /// `~/.claude-swap-backup` left from before the XDG move.
    ///
    /// Refused while a session-mode Claude Code runs (or a session record
    /// cannot be read): purging would pull a live profile out from under it.
    /// Asks first; end of input is no.
    ///
    /// One file is left on purpose: the session migration lock in
    /// `~/.claude`, an empty lock file. Deleting a lock another launch may
    /// hold lets a third take a fresh copy of it at the same time.
    pub fn purge(&self) -> Result<()> {
        self.refuse_session_shell()?;
        let p = &self.console.printer;
        let legacy = legacy_backup_root(&self.env);
        let legacy_distinct = legacy != self.backup_dir;

        let sessions_root = self.backup_dir.join("sessions");
        let mut session_dirs: Vec<_> = std::fs::read_dir(&sessions_root)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        session_dirs.sort();
        let name = |d: &Path| {
            d.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let mut live = Vec::new();
        let mut unreadable = Vec::new();
        for d in &session_dirs {
            let (sessions, bad) = scan_live_sessions(&self.env, d);
            if !sessions.is_empty() {
                let pids: Vec<String> = sessions.iter().map(|s| s.pid.to_string()).collect();
                live.push(format!("{} (PID {})", name(d), pids.join(", ")));
            } else if bad > 0 {
                unreadable.push(format!("{} ({bad} record(s))", name(d)));
            }
        }
        if !live.is_empty() {
            return Err(Error::Session(format!(
                "Live session-mode Claude instance(s) found: {}. Exit them first, then retry \
                 --purge.",
                live.join("; ")
            )));
        }
        if !unreadable.is_empty() {
            return Err(Error::Session(format!(
                "Session records that could not be read: {}. Whether a Claude instance is live \
                 cannot be determined, and purging would pull a live profile out from under it. \
                 Repair or remove them, then retry --purge.",
                unreadable.join("; ")
            )));
        }

        let macos = self.env.platform == Platform::MacOs;
        self.console
            .warning("This will remove ALL claude-swap data from your system:");
        self.console.line(&format!(
            "  - Backup directory: {}",
            self.backup_dir.display()
        ));
        if legacy_distinct && legacy.exists() {
            self.console.line(&format!(
                "  - Legacy backup directory: {}",
                legacy.display()
            ));
        }
        if macos {
            self.console
                .line("  - All stored account credentials (macOS Keychain and/or files)");
        } else {
            self.console.line("  - All stored account credential files");
        }
        if !session_dirs.is_empty() {
            self.console
                .line("  - All session profiles and their Keychain entries");
        }
        // The quarantine tree goes with the backup dir. Every file in it is
        // the losing half of a transcript collision that history migration
        // refused to delete, and nothing else holds a copy: its own count,
        // its own warning colour.
        let quarantined = self.quarantined_history_files();
        if quarantined > 0 {
            self.console.warning(&format!(
                "  - {quarantined} quarantined conversation transcript(s) in {}",
                self.backup_dir.join(QUARANTINE_DIRNAME).display()
            ));
            self.console.line(&p.dimmed(
                "    These are the ONLY remaining copy of the losing half of each collided",
            ));
            self.console.line(&p.dimmed(
                "    session — history migration parked them here rather than deleting them.",
            ));
            self.console
                .line(&p.dimmed("    Copy them somewhere else first if you want them."));
        }
        self.console.line("");
        self.console
            .line(&p.dimmed("Note: This does NOT affect your current Claude Code login."));
        self.console.line("");

        let confirm = self
            .console
            .prompt("Are you sure you want to purge all data? [y/N] ")
            .unwrap_or_default();
        if confirm.to_lowercase() != "y" {
            self.console.line(&p.dimmed("Cancelled"));
            return Ok(());
        }

        let mut removed: Vec<String> = Vec::new();
        // Backups may be in the Keychain and/or `.enc` files on macOS (the
        // automatic file fallback); elsewhere they are files only. Errors
        // are ignored: purge removes what it can.
        if let Some(data) = self.get_sequence_data().ok().flatten() {
            for (num, info) in super::roster::accounts_of(&data).into_iter().flatten() {
                let email = info
                    .get("email")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let mut nums = vec![num.as_str()];
                if num != "None" {
                    nums.push("None");
                }
                let usernames: Vec<String> = nums
                    .iter()
                    .map(|n| format!("account-{n}-{email}"))
                    .collect();
                for n in &nums {
                    let file = self.credentials_dir.join(format!(".creds-{n}-{email}.enc"));
                    if file.exists()
                        && self.env.check_write(&file).is_ok()
                        && std::fs::remove_file(&file).is_ok()
                    {
                        removed.push(format!("Credential file: {}", name(&file)));
                    }
                }
                if macos {
                    for user in &usernames {
                        if self.env.keychain.delete(SECURITY_SERVICE, user).is_ok() {
                            removed.push(format!("Credential: {user}"));
                        }
                    }
                    // Items the legacy `keyring` library stored (service
                    // `claude-code`) that its migration left behind. Checked
                    // first so the summary lists only items that were there.
                    for user in &usernames {
                        if self.env.keychain.exists(KEYRING_SERVICE, user)
                            && self.env.keychain.delete(KEYRING_SERVICE, user).is_ok()
                        {
                            removed.push(format!("Legacy keyring credential: {user}"));
                        }
                    }
                }
            }
        }

        // Session-profile Keychain items go BEFORE the backup dir: their
        // hashed service names derive from the dir paths.
        if !session_dirs.is_empty() {
            for d in &session_dirs {
                delete_macos_keychain_entry(&self.env, d);
            }
            let names: Vec<String> = session_dirs.iter().map(|d| name(d)).collect();
            removed.push(format!("Session profiles: {}", names.join(", ")));
        }

        if self.backup_dir.exists() {
            self.env.check_write(&self.backup_dir)?;
            std::fs::remove_dir_all(&self.backup_dir)?;
            removed.push(format!("Directory: {}", self.backup_dir.display()));
        }
        // A stale legacy directory (a partial pre-migration state, or files
        // re-created after the move).
        if legacy_distinct
            && legacy.exists()
            && self.env.check_write(&legacy).is_ok()
            && std::fs::remove_dir_all(&legacy).is_ok()
        {
            removed.push(format!("Legacy directory: {}", legacy.display()));
        }

        if removed.is_empty() {
            self.console.line(&format!(
                "\n{}",
                p.dimmed("No claude-swap data found to remove.")
            ));
        } else {
            self.console.line(&format!("\n{}", p.accent("Removed:")));
            for item in &removed {
                self.console.line(&format!("  {} {item}", p.dimmed("-")));
            }
        }
        self.console
            .line(&format!("\n{}", p.accent("Purge complete.")));
        Ok(())
    }
}
