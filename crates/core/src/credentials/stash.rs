//! Internal safety copies of unclaimed credentials.
//!
//! Write-only preservation of live credential bytes a switch attributed to
//! someone other than the outgoing slot: the live store is never overwritten
//! without preserving what was in it, since the bytes may be the only copy of
//! some account's refresh token. Entries are append-only base64 files
//! (`.unclaimed-<id>.enc`) with a JSON manifest (`.unclaimed-manifest.json`)
//! carrying the classification evidence. Nothing consumes them automatically;
//! recovery is `cswap login N`.
//!
//! Deliberately 0600 files on every platform, never the Keychain: a failed
//! safety-copy write aborts the switch by design, and that path must not
//! inherit the Keychain's failure modes.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::backup::b64_decode;
use super::{CredentialStore, ensure_private_dir};
use crate::fsutil::{self, WriteOptions};
use crate::locking::{self, FileLock};
use crate::{Env, Error, Result, pyjson};

/// The manifest read's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestVerdict {
    /// Read, or genuinely absent: the rows are what they are.
    Ok,
    /// The bytes exist and could not be read. Transient; callers defer.
    Unreadable,
    /// The bytes were read and are not a manifest. Permanent; the repair is
    /// the set-aside a manifest write performs, so mutators proceed.
    Corrupt,
}

/// Write JSON (indent 2) through a symlink, with the directory cswap owns
/// made 0700 and the file 0600. Ports `settings.atomic_write_json`.
fn atomic_write_json(env: &Env, path: &Path, data: &Value) -> Result<()> {
    let target = fsutil::publish_target(path)?;
    if let Some(parent) = target.parent() {
        env.check_write(parent)?;
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        // The link's own parent, not the target's: never narrow a directory
        // that belongs to something else.
        use std::os::unix::fs::PermissionsExt;
        env.check_write(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    fsutil::atomic_write_text(
        env,
        &target,
        &pyjson::dumps_indent2(data),
        WriteOptions::default(),
    )
}

/// Six random hex digits (`secrets.token_hex(3)`): keeps entry ids unique even
/// for identical bytes stashed within one second.
fn nonce() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    h.write_u32(std::process::id());
    format!("{:06x}", h.finish() & 0xff_ffff)
}

impl CredentialStore {
    pub(super) fn stash_manifest_path(&self) -> PathBuf {
        self.layout.credentials_dir.join(".unclaimed-manifest.json")
    }

    pub(super) fn stash_entry_path(&self, entry_id: &str) -> PathBuf {
        self.layout
            .credentials_dir
            .join(format!(".unclaimed-{entry_id}.enc"))
    }

    /// The manifest's entries with a three-way verdict.
    ///
    /// "No rows" and "could not establish the rows" have opposite
    /// consequences: a stash row is the sole record of a generation a prior
    /// pass already consumed, so reading a failure as "nothing stashed" POSTs
    /// the spent generation. The read itself decides, not an existence check.
    /// Undecodable bytes are corrupt, not unreadable; so is a parseable
    /// document without an object `entries`.
    pub fn read_stash_manifest_ex(&self) -> (Map<String, Value>, ManifestVerdict) {
        let raw = match std::fs::read(self.stash_manifest_path()) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return (Map::new(), ManifestVerdict::Ok);
            }
            Err(e) => {
                log::warn!("Unclaimed manifest unreadable: {e}");
                return (Map::new(), ManifestVerdict::Unreadable);
            }
        };
        let doc = std::str::from_utf8(&raw)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<Value>(t).map_err(|e| e.to_string()));
        let entries = match doc {
            Ok(Value::Object(mut m)) => m.shift_remove("entries"),
            Ok(_) => {
                log::warn!("Failed to read unclaimed manifest: not a JSON object");
                return (Map::new(), ManifestVerdict::Corrupt);
            }
            Err(e) => {
                log::warn!("Failed to read unclaimed manifest: {e}");
                return (Map::new(), ManifestVerdict::Corrupt);
            }
        };
        match entries {
            Some(Value::Object(e)) => (e, ManifestVerdict::Ok),
            _ => {
                log::warn!("Unclaimed manifest parses but has no valid 'entries' member");
                (Map::new(), ManifestVerdict::Corrupt)
            }
        }
    }

    /// Whether any stashed credential's bytes are on disk. Asked when the
    /// manifest is corrupt, to tell "nothing at risk" from "a consumed
    /// generation's only copy is right here". Unknowable answers true; a
    /// missing directory answers false (nothing was ever stashed).
    pub fn stash_entry_files_exist(&self) -> bool {
        let entries = match std::fs::read_dir(&self.layout.credentials_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        for entry in entries {
            let Ok(entry) = entry else { return true };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".unclaimed-") && name.ends_with(".enc") {
                return true;
            }
        }
        false
    }

    pub fn read_stash_manifest(&self) -> Map<String, Value> {
        self.read_stash_manifest_ex().0
    }

    /// Rewrite the manifest. A corrupt one is set aside as
    /// `.unclaimed-manifest.json.corrupt-<unix seconds>` rather than clobbered:
    /// its rows are classification evidence. Failing closed instead would
    /// brick switching, since a stash-write failure aborts the switch.
    pub(super) fn write_stash_manifest(&self, entries: Map<String, Value>) -> Result<()> {
        ensure_private_dir(&self.env, &self.layout.credentials_dir)?;
        let path = self.stash_manifest_path();
        if path.exists() {
            let parses = std::fs::read_to_string(&path)
                .ok()
                .is_some_and(|t| serde_json::from_str::<Value>(&t).is_ok());
            if !parses {
                let secs = self
                    .now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let name = format!(".unclaimed-manifest.json.corrupt-{secs}");
                let aside = path.with_file_name(&name);
                match self
                    .env
                    .check_write(&aside)
                    .and_then(|()| std::fs::rename(&path, &aside).map_err(Error::from))
                {
                    Ok(()) => log::warn!("Unreadable unclaimed manifest preserved as {name}"),
                    Err(e) => log::warn!("Could not preserve corrupt unclaimed manifest: {e}"),
                }
            }
        }
        atomic_write_json(
            &self.env,
            &path,
            &json!({"schemaVersion": 1, "entries": Value::Object(entries)}),
        )
    }

    /// Apply `mutate` to the manifest as one atomic step, under its own lock
    /// (`.unclaimed-manifest.lock`).
    ///
    /// Not the slot lock: the stash writer runs precisely because the slot
    /// lock was unavailable. Unsynchronized, concurrent rewrites drop each
    /// other's rows (50 of 80 lost with three workers). An unreadable manifest
    /// is refused: rewriting from an empty read would orphan every row.
    /// A corrupt one proceeds, so the set-aside can happen at all.
    pub(super) fn mutate_stash_manifest(
        &self,
        mutate: impl FnOnce(&mut Map<String, Value>),
    ) -> Result<()> {
        ensure_private_dir(&self.env, &self.layout.credentials_dir)?;
        let _lock = FileLock::hold(
            &self.env,
            &self.stash_manifest_path().with_extension("lock"),
            locking::DEFAULT_TIMEOUT,
        )?;
        let (mut entries, verdict) = self.read_stash_manifest_ex();
        if verdict == ManifestVerdict::Unreadable {
            return Err(Error::CredentialRead(
                "the unclaimed manifest is unreadable; refusing to rewrite it from an empty \
                 read, which would orphan every stashed successor it maps"
                    .into(),
            ));
        }
        mutate(&mut entries);
        self.write_stash_manifest(entries)
    }

    /// Stash a credential of unknown provenance; returns the entry id
    /// (`<UTC %Y%m%dT%H%M%S>-<sha256[:12]>-<6 hex>`).
    ///
    /// Fails loudly: a successful stash is the licence to overwrite the live
    /// store. The entry file is written before the manifest row: bytes without
    /// a row are recoverable, a row without bytes is not.
    pub fn write_unclaimed_credential(
        &self,
        credentials: &str,
        context: Map<String, Value>,
    ) -> Result<String> {
        let now: chrono::DateTime<chrono::Utc> = self.now().into();
        let digest = Sha256::digest(credentials.as_bytes());
        let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
        let entry_id = format!("{}-{hex}-{}", now.format("%Y%m%dT%H%M%S"), nonce());
        self.atomic_b64_write(&self.stash_entry_path(&entry_id), credentials)?;
        let mut row = Map::new();
        row.insert(
            "createdAt".into(),
            Value::String(now.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        );
        row.extend(context);
        let id = entry_id.clone();
        self.mutate_stash_manifest(move |entries| {
            entries.insert(id, Value::Object(row));
        })?;
        Ok(entry_id)
    }

    /// Manifest entries by id, plus orphaned entry files (`{"createdAt": null}`).
    pub fn list_unclaimed_credentials(&self) -> Map<String, Value> {
        let mut entries = self.read_stash_manifest();
        if let Ok(dir) = std::fs::read_dir(&self.layout.credentials_dir) {
            for entry in dir.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if let Some(id) = name
                    .strip_prefix(".unclaimed-")
                    .and_then(|r| r.strip_suffix(".enc"))
                {
                    entries
                        .entry(id.to_owned())
                        .or_insert_with(|| json!({"createdAt": null}));
                }
            }
        }
        entries
    }

    /// Decode one stashed credential: `(value, unreadable)`.
    ///
    /// `unreadable` when the file exists but could not be read: the entry is
    /// the sole copy of a consumed generation, so a transient failure must not
    /// read as "nothing to adopt". Absent or corrupt is `("", false)`.
    pub fn read_unclaimed_credential(&self, entry_id: &str) -> (String, bool) {
        let raw = match std::fs::read(self.stash_entry_path(entry_id)) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (String::new(), false),
            Err(e) => {
                log::warn!("Unclaimed credential {entry_id} unreadable: {e}");
                return (String::new(), true);
            }
        };
        match b64_decode(&raw) {
            Some(v) => (v, false),
            None => {
                log::warn!("Failed to decode unclaimed credential {entry_id}");
                (String::new(), false)
            }
        }
    }

    /// Delete a stash entry (bytes and manifest row) after it was adopted.
    /// The manifest step's failure is returned; callers retiring an entry
    /// after a store write swallow it.
    pub fn remove_unclaimed_credential(&self, entry_id: &str) -> Result<()> {
        let path = self.stash_entry_path(entry_id);
        let removed =
            self.env
                .check_write(&path)
                .and_then(|()| match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
                    _ => Ok(()),
                });
        if let Err(e) = removed {
            log::warn!("Failed to remove unclaimed credential {entry_id}: {e}");
        }
        self.mutate_stash_manifest(|entries| {
            entries.shift_remove(entry_id);
        })
    }
}
