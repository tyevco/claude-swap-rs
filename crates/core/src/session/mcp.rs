//! The `mcpServers` mirror (issue #139). Ports
//! `SessionManager._sync_mcp_servers` through `_is_valid_stash`.

use std::path::Path;

use serde_json::{Map, Value, json};

use super::manager::SessionManager;
use super::{MCP_DISPLACED_STASH, MCP_KEY, MCP_MIRROR_MARKER, guard, load_json_object};
use crate::claude_locks::{CONFIG_STALENESS, proper_lockfile};
use crate::paths::default_global_config_path;
use crate::settings::atomic_write_json;

impl SessionManager<'_> {
    /// Mirror the default profile's user-scope `mcpServers` into a profile.
    ///
    /// A pure mirror: the default profile is the single source of truth, so
    /// adds, edits and deletions all propagate, and MCP changes made inside a
    /// session are overwritten the next time cswap prepares the profile.
    /// Nothing flows back, and per-project (`projects[…].mcpServers`) entries
    /// are untouched on both sides.
    ///
    /// `share == false` removes the mirrored key, but only from profiles that
    /// adopted mirroring ([`MCP_MIRROR_MARKER`]), so `--no-share` never
    /// destroys session-local definitions from before mirroring. The first
    /// mirror on an unadopted profile stashes the definitions it would
    /// displace into [`MCP_DISPLACED_STASH`] (write-once) before resetting.
    ///
    /// Fail-open throughout: an unreadable or malformed file on either side, a
    /// symlinked target, or a contended lock leaves the profile untouched and
    /// never blocks the launch. The adopted in-sync steady state takes no lock
    /// and writes nothing; first adoption always goes through the lock, so the
    /// marker never certifies a state a concurrent claude changed between the
    /// read and the touch.
    pub(crate) fn sync_mcp_servers(&self, session_dir: &Path, share: bool) {
        let config_path = session_dir.join(".claude.json");
        let marker = session_dir.join(MCP_MIRROR_MARKER);

        let mut source = if share {
            match self.read_mcp_source() {
                Some(s) => s,
                None => return,
            }
        } else if marker.exists() {
            Map::new() // remove what was mirrored; restored on a share run
        } else {
            return; // never adopted: --no-share must not touch local data
        };

        // Type-check before reading: reading a FIFO would hang the launch,
        // and a symlinked target must never be written through or replaced.
        if !config_path.exists() {
            return; // the bootstrap and validation own a missing config
        }
        if config_path.is_symlink() || !config_path.is_file() {
            log::warn!(
                "Not syncing MCP servers: {} is not a regular file.",
                config_path.display()
            );
            return;
        }
        let Some(existing) = load_json_object(&config_path) else {
            return; // the bootstrap and validation own a broken config
        };
        let Some(target) = mcp_of(&existing) else {
            log::warn!("Not syncing MCP servers: the profile's {MCP_KEY} is not an object.");
            return;
        };
        if target == source && (!share || marker.exists()) {
            return;
        }

        // The lock a claude running in this profile takes for its own
        // .claude.json writes (CLAUDE_CONFIG_DIR is the profile), so the splice
        // below never interleaves with them.
        let lock_dir = session_dir.join(".claude.json.lock");
        let lock = self.take_config_lock(&lock_dir);
        let _lock = match lock {
            Ok(l) => l,
            Err(e) => {
                log::warn!("Could not sync MCP servers ({e}) — skipping this launch.");
                return;
            }
        };
        // Re-read both sides: a writer that waited here must not clobber a
        // newer mirror with its stale pre-lock snapshot.
        if share {
            match self.read_mcp_source() {
                Some(s) => source = s,
                None => return,
            }
        }
        if config_path.is_symlink() || !config_path.is_file() {
            return;
        }
        let Some(mut existing) = load_json_object(&config_path) else {
            return;
        };
        let Some(target) = mcp_of(&existing) else {
            return;
        };
        if target == source {
            if share {
                self.ensure_mcp_marker(&marker);
            }
            return;
        }
        if share && !marker.exists() {
            let displaced: Map<String, Value> = target
                .iter()
                .filter(|(name, value)| source.get(*name) != Some(value))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !displaced.is_empty() && !self.stash_displaced_mcp(session_dir, displaced) {
                return; // never destroy the only copy
            }
        }
        if source.is_empty() {
            // Claude Code strips default-valued keys itself; match it.
            existing.shift_remove(MCP_KEY);
        } else {
            existing.insert(MCP_KEY.into(), Value::Object(source));
        }
        if let Err(e) = self.write_json(&config_path, &existing) {
            log::warn!("Could not sync MCP servers: {e}");
            return;
        }
        if share {
            // Only after a successful write: an unadopted profile whose marker
            // fails to land retries next launch, already in sync by then.
            self.ensure_mcp_marker(&marker);
        }
    }

    /// The default profile's user-scope `mcpServers`, or `None` if unusable.
    ///
    /// An empty map and `None` differ: a readable config without the key has
    /// no user servers (the empty map propagates the removal), while a missing
    /// or corrupt config or a non-object key leaves the profile untouched.
    /// Reads the default-home path, ignoring `CLAUDE_CONFIG_DIR`: a nested
    /// `cswap run` must not source from another session. No lock: Claude
    /// Code's writes are atomic.
    fn read_mcp_source(&self) -> Option<Map<String, Value>> {
        let config = load_json_object(&default_global_config_path(&self.sw.env))?;
        mcp_of(&config)
    }

    /// Claude Code's lock on the profile's `.claude.json`.
    fn take_config_lock(&self, lock_dir: &Path) -> crate::Result<crate::claude_locks::ProperLock> {
        #[cfg(test)]
        self.hooks
            .fault(super::tests::kit::Point::ProperLock)
            .map_err(crate::Error::Io)?;
        proper_lockfile(
            &self.sw.env,
            lock_dir,
            self.timeouts.mcp_lock,
            CONFIG_STALENESS,
        )
    }

    fn write_json(&self, path: &Path, data: &Map<String, Value>) -> crate::Result<()> {
        #[cfg(test)]
        self.hooks
            .fault(super::tests::kit::Point::WriteJson { path })?;
        atomic_write_json(&self.sw.env, path, data)
    }

    fn ensure_mcp_marker(&self, marker: &Path) {
        if marker.exists() {
            return;
        }
        let touched = guard(&self.sw.env, marker).and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(marker)
                .map(drop)
        });
        if let Err(e) = touched {
            log::warn!(
                "Could not write {}: {e}",
                marker.file_name().unwrap_or_default().to_string_lossy()
            );
        }
    }

    /// Save definitions the first mirror would displace; `false` aborts it.
    ///
    /// Write-once: a stash left by an earlier interrupted adoption is the
    /// pre-mirroring data and must not be overwritten with mirror noise. Only
    /// a VALID stash counts as a saved copy: a directory, symlink or unrelated
    /// file squatting on the name blocks the reset.
    fn stash_displaced_mcp(&self, session_dir: &Path, displaced: Map<String, Value>) -> bool {
        let stash = session_dir.join(MCP_DISPLACED_STASH);
        if stash.is_symlink() || stash.exists() {
            if is_valid_stash(&stash) {
                return true;
            }
            log::warn!(
                "{MCP_DISPLACED_STASH} exists but is not a valid stash; leaving the profile's MCP \
                 servers in place."
            );
            return false;
        }
        let payload = json!({"schemaVersion": 1, MCP_KEY: displaced});
        if let Err(e) = self.write_json(&stash, payload.as_object().expect("object literal")) {
            log::warn!("Could not stash the profile's MCP servers ({e}); leaving them in place.");
            return false;
        }
        self.dimmed(&format!(
            "Session MCP servers now mirror your default profile; the profile's previous \
             definitions were saved to {MCP_DISPLACED_STASH}."
        ));
        true
    }
}

/// A config's `mcpServers`: the object, an empty one when absent, `None` when
/// present but not an object.
fn mcp_of(config: &Map<String, Value>) -> Option<Map<String, Value>> {
    match config.get(MCP_KEY) {
        None => Some(Map::new()),
        Some(Value::Object(m)) => Some(m.clone()),
        Some(_) => None,
    }
}

fn is_valid_stash(stash: &Path) -> bool {
    if stash.is_symlink() || !stash.is_file() {
        return false;
    }
    load_json_object(stash).is_some_and(|d| matches!(d.get(MCP_KEY), Some(Value::Object(_))))
}
