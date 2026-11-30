//! Directory → account mappings for `cswap run` auto-resolution. Ports
//! `mappings.py` (and `models.get_timestamp`, as [`timestamp`]).
//!
//! Maps a normalized absolute directory path to a stored account identity
//! (email + organizationUuid). `cswap run` with no account argument resolves
//! the current working directory to the nearest mapped ancestor and launches
//! that account in session mode.
//!
//! Persisted to `<backup root>/mappings.json` as
//! `{"schemaVersion": 1, "mappings": {<dir>: {"email", "organizationUuid", "added"}}}`.
//! Identity is stored as the stable (email, organizationUuid) composite rather
//! than the slot number, since slot numbers are reused when accounts are
//! removed and re-added. This module never looks at slots: callers resolve an
//! entry's (email, org) to a live slot themselves.
//!
//! Entries are kept as JSON values, not a typed struct, so a load and rewrite
//! carries every other entry through unchanged.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::credentials::services::resolve_lenient;
use crate::fsutil::{WriteOptions, atomic_write_text};
use crate::{Env, Platform, Result, pyjson};

pub const SCHEMA_VERSION: u64 = 1;
pub const MAPPINGS_FILE: &str = "mappings.json";

/// The current UTC time as `YYYY-MM-DDTHH:MM:SSZ` (`models.get_timestamp`).
pub fn timestamp(env: &Env) -> String {
    let now: chrono::DateTime<chrono::Utc> = env.clock.now().into();
    now.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Normalize a path to a stable, comparable mapping key.
///
/// Expands a leading `~` to the home directory, makes the path absolute,
/// resolves symlinks (non-strictly: a missing tail is kept as typed), and
/// applies `os.path.normcase` (case-folding and `/` → `\` on Windows, nothing
/// elsewhere), so the same directory always produces the same key however it
/// was typed. `~user` is left alone. A relative path is taken against the
/// process's working directory, as Python's `Path.resolve` does.
pub fn normalize_path(env: &Env, p: &Path) -> String {
    let expanded = expand_user(env, p);
    let resolved = resolve_lenient(&expanded)
        .or_else(|_| std::path::absolute(&expanded))
        .unwrap_or(expanded);
    normcase(&strip_verbatim(&resolved.to_string_lossy()), env.platform)
}

/// `Path.expanduser` for `~` and `~/...`.
fn expand_user(env: &Env, p: &Path) -> PathBuf {
    let mut components = p.components();
    match components.next() {
        Some(std::path::Component::Normal(first)) if first == "~" => {
            env.home.join(components.as_path())
        }
        _ => p.to_path_buf(),
    }
}

/// Drop the `\\?\` prefix `canonicalize` adds on Windows, which Python's
/// `resolve` does not produce: `\\?\C:\x` → `C:\x`, `\\?\UNC\h\s` → `\\h\s`.
fn strip_verbatim(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        s.to_owned()
    }
}

/// `os.path.normcase`: `ntpath` lowercases and turns `/` into `\`; `posixpath`
/// returns the path unchanged.
fn normcase(s: &str, platform: Platform) -> String {
    if platform == Platform::Windows {
        s.replace('/', "\\").to_lowercase()
    } else {
        s.to_owned()
    }
}

/// Reads and writes `<backup root>/mappings.json`.
#[derive(Debug, Clone)]
pub struct MappingStore {
    env: Env,
    path: PathBuf,
}

impl MappingStore {
    pub fn new(env: Env, backup_dir: &Path) -> Self {
        MappingStore {
            env,
            path: backup_dir.join(MAPPINGS_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The normalized-path → entry map; empty when the file is missing or corrupt.
    pub fn load(&self) -> Map<String, Value> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Map::new();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(mut data)) => match data.remove("mappings") {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            },
            _ => Map::new(),
        }
    }

    /// The full mapping table.
    pub fn all(&self) -> Map<String, Value> {
        self.load()
    }

    /// Exact-match lookup for a path (no ancestor walk).
    pub fn get(&self, path: &Path) -> Option<Value> {
        self.load().remove(&normalize_path(&self.env, path))
    }

    /// Upsert a mapping for `path` and persist atomically.
    pub fn set(&self, path: &Path, email: &str, org_uuid: &str) -> Result<()> {
        let mut mappings = self.load();
        mappings.insert(
            normalize_path(&self.env, path),
            json!({
                "email": email,
                "organizationUuid": org_uuid,
                "added": timestamp(&self.env),
            }),
        );
        self.write(&mappings)
    }

    /// Delete the mapping for `path`; whether one was removed.
    pub fn remove(&self, path: &Path) -> Result<bool> {
        let mut mappings = self.load();
        if mappings
            .shift_remove(&normalize_path(&self.env, path))
            .is_none_or(|v| v.is_null())
        {
            // Python's `pop(key, None) is None` also treats a stored `null` as
            // absent and leaves the file as it was.
            return Ok(false);
        }
        self.write(&mappings)?;
        Ok(true)
    }

    /// Drop every mapping pointing at (email, org_uuid); the number removed.
    /// A missing or empty `organizationUuid` matches an empty `org_uuid`.
    pub fn prune_account(&self, email: &str, org_uuid: &str) -> Result<usize> {
        let mut mappings = self.load();
        let before = mappings.len();
        mappings.retain(|_, entry| {
            let entry_email = entry.get("email").and_then(Value::as_str);
            let entry_org = match entry.get("organizationUuid") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                Some(_) => return true,
            };
            !(entry_email == Some(email) && entry_org == org_uuid)
        });
        let removed = before - mappings.len();
        if removed > 0 {
            self.write(&mappings)?;
        }
        Ok(removed)
    }

    /// (key, entry) of the longest mapped ancestor of `cwd`, `cwd` included.
    ///
    /// The most specific match wins, so nested folders inherit the closest
    /// mapping. Ancestry is by whole components: `/foo/bar` does not match
    /// `/foo/barbaz`. All candidates lie on the single root→cwd chain, so the
    /// longest key is the deepest match.
    pub fn resolve(&self, cwd: &Path) -> Option<(String, Value)> {
        let target_key = normalize_path(&self.env, cwd);
        let target = Path::new(&target_key);
        let mut best: Option<(String, Value)> = None;
        for (key, entry) in self.load() {
            if target.starts_with(Path::new(&key))
                && best.as_ref().is_none_or(|(k, _)| key.len() > k.len())
            {
                best = Some((key, entry));
            }
        }
        best
    }

    /// Atomically write the mappings file, its directory created 0700.
    fn write(&self, mappings: &Map<String, Value>) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            self.env.check_write(parent)?;
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        let payload = pyjson::dumps_indent2(&json!({
            "schemaVersion": SCHEMA_VERSION,
            "mappings": mappings,
        }));
        atomic_write_text(&self.env, &self.path, &payload, WriteOptions::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fx {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        store: MappingStore,
    }

    impl Fx {
        fn new() -> Fx {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            let env = Env::sandbox(&root, Platform::Linux);
            let store = MappingStore::new(env, &root.join("backup"));
            Fx {
                _tmp: tmp,
                root,
                store,
            }
        }

        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.root.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            p
        }

        fn key(&self, p: &Path) -> String {
            normalize_path(&self.store.env, p)
        }
    }

    fn email(entry: &Value) -> &str {
        entry["email"].as_str().unwrap()
    }

    #[test]
    fn set_then_get_exact() {
        let fx = Fx::new();
        let repo = fx.dir("work/app");
        fx.store.set(&repo, "work@co.com", "org-1").unwrap();

        let entry = fx.store.get(&repo).unwrap();
        assert_eq!(email(&entry), "work@co.com");
        assert_eq!(entry["organizationUuid"], "org-1");
        let added = entry["added"].as_str().unwrap();
        assert_eq!(added.len(), "2026-01-01T00:00:00Z".len());
        assert!(added.ends_with('Z'));
    }

    #[test]
    fn get_missing_returns_none() {
        let fx = Fx::new();
        assert!(fx.store.get(&fx.root.join("nope")).is_none());
    }

    #[test]
    fn resolve_exact_dir() {
        let fx = Fx::new();
        let repo = fx.dir("repo");
        fx.store.set(&repo, "a@x.com", "").unwrap();

        let (key, entry) = fx.store.resolve(&repo).unwrap();
        assert_eq!(key, fx.key(&repo));
        assert_eq!(email(&entry), "a@x.com");
    }

    #[test]
    fn resolve_nested_subdir_inherits() {
        let fx = Fx::new();
        let repo = fx.dir("repo");
        let sub = fx.dir("repo/src/deep");
        fx.store.set(&repo, "a@x.com", "").unwrap();

        assert_eq!(email(&fx.store.resolve(&sub).unwrap().1), "a@x.com");
    }

    #[test]
    fn resolve_longest_ancestor_wins() {
        let fx = Fx::new();
        let outer = fx.dir("work");
        let inner = fx.dir("work/client");
        let cwd = fx.dir("work/client/src");
        fx.store.set(&outer, "outer@x.com", "").unwrap();
        fx.store.set(&inner, "inner@x.com", "").unwrap();

        assert_eq!(email(&fx.store.resolve(&cwd).unwrap().1), "inner@x.com");
    }

    #[test]
    fn resolve_sibling_prefix_does_not_match() {
        let fx = Fx::new();
        let mapped = fx.dir("foo/bar");
        let sibling = fx.dir("foo/barbaz");
        fx.store.set(&mapped, "a@x.com", "").unwrap();

        assert!(fx.store.resolve(&sibling).is_none());
    }

    #[test]
    fn resolve_unmapped_returns_none() {
        let fx = Fx::new();
        fx.store.set(&fx.root.join("a"), "a@x.com", "").unwrap();
        let other = fx.dir("b");
        assert!(fx.store.resolve(&other).is_none());
    }

    #[test]
    fn remove() {
        let fx = Fx::new();
        let repo = fx.dir("repo");
        fx.store.set(&repo, "a@x.com", "").unwrap();

        assert!(fx.store.remove(&repo).unwrap());
        assert!(fx.store.get(&repo).is_none());
        assert!(!fx.store.remove(&repo).unwrap(), "already gone");
    }

    #[test]
    fn set_overwrites_same_key() {
        let fx = Fx::new();
        let repo = fx.dir("repo");
        fx.store.set(&repo, "a@x.com", "").unwrap();
        fx.store.set(&repo, "b@x.com", "org-9").unwrap();

        let entry = fx.store.get(&repo).unwrap();
        assert_eq!(email(&entry), "b@x.com");
        assert_eq!(entry["organizationUuid"], "org-9");
        assert_eq!(fx.store.all().len(), 1);
    }

    #[test]
    fn prune_account() {
        let fx = Fx::new();
        let (a, b, c) = (fx.dir("a"), fx.dir("b"), fx.dir("c"));
        fx.store.set(&a, "work@x.com", "org-1").unwrap();
        fx.store.set(&b, "work@x.com", "org-1").unwrap();
        fx.store.set(&c, "personal@x.com", "").unwrap();

        assert_eq!(fx.store.prune_account("work@x.com", "org-1").unwrap(), 2);
        assert!(fx.store.get(&a).is_none());
        assert!(fx.store.get(&b).is_none());
        assert!(fx.store.get(&c).is_some());
    }

    #[test]
    fn prune_treats_a_missing_org_as_empty() {
        let fx = Fx::new();
        std::fs::create_dir_all(fx.root.join("backup")).unwrap();
        std::fs::write(
            fx.store.path(),
            r#"{"schemaVersion": 1, "mappings": {"/p": {"email": "p@x.com"}, "/q": {"email": "p@x.com", "organizationUuid": null}}}"#,
        )
        .unwrap();
        assert_eq!(fx.store.prune_account("p@x.com", "").unwrap(), 2);
    }

    #[test]
    fn load_missing_file_is_empty() {
        let fx = Fx::new();
        assert!(fx.store.load().is_empty());
        assert!(fx.store.all().is_empty());
        assert!(fx.store.resolve(&fx.root).is_none());
    }

    #[test]
    fn load_corrupt_file_is_empty() {
        let fx = Fx::new();
        std::fs::create_dir_all(fx.root.join("backup")).unwrap();
        std::fs::write(fx.store.path(), "{ not json").unwrap();
        assert!(fx.store.load().is_empty());
        std::fs::write(fx.store.path(), r#"{"mappings": []}"#).unwrap();
        assert!(fx.store.load().is_empty());
    }

    #[test]
    fn normalize_path_expands_and_resolves() {
        let fx = Fx::new();
        let repo = fx.dir("repo");
        let a = fx.key(&repo);
        let b = fx.key(Path::new(&format!("{}/", repo.display())));
        let c = fx.key(&repo.join("."));
        assert_eq!(a, b);
        assert_eq!(a, c);

        let home = &fx.store.env.home;
        assert_eq!(
            fx.key(Path::new("~/proj")),
            home.join("proj").to_string_lossy()
        );
    }

    #[cfg(unix)]
    #[test]
    fn normalize_path_resolves_symlinks() {
        let fx = Fx::new();
        let real = fx.dir("real");
        let link = fx.root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(fx.key(&link), fx.key(&real));
    }

    #[test]
    fn normcase_folds_only_on_windows() {
        assert_eq!(
            normcase(r"C:/Work/Repo", Platform::Windows),
            r"c:\work\repo"
        );
        assert_eq!(normcase("/Work/Repo", Platform::MacOs), "/Work/Repo");
        assert_eq!(normcase("/Work/Repo", Platform::Linux), "/Work/Repo");
        assert_eq!(strip_verbatim(r"\\?\C:\x"), r"C:\x");
        assert_eq!(strip_verbatim(r"\\?\UNC\h\s"), r"\\h\s");
    }

    #[test]
    fn persisted_schema() {
        let fx = Fx::new();
        let repo = fx.dir("repo");
        fx.store.set(&repo, "a@x.com", "org-1").unwrap();

        let text = std::fs::read_to_string(fx.store.path()).unwrap();
        let data: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(data["schemaVersion"], 1);
        assert!(data["mappings"].get(fx.key(&repo)).is_some());
        assert!(
            text.starts_with("{\n  \"schemaVersion\": 1,\n  \"mappings\": {"),
            "json.dumps(indent=2) layout"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&fx.root.join("backup")), 0o700);
            assert_eq!(mode(fx.store.path()), 0o600);
        }
    }

    #[test]
    fn a_rewrite_keeps_other_entries_as_they_were() {
        let fx = Fx::new();
        std::fs::create_dir_all(fx.root.join("backup")).unwrap();
        std::fs::write(
            fx.store.path(),
            r#"{"schemaVersion": 1, "mappings": {"/z": {"email": "z@x.com", "extra": [1]}}}"#,
        )
        .unwrap();
        fx.store.set(&fx.dir("repo"), "a@x.com", "").unwrap();
        let all = fx.store.all();
        assert_eq!(all["/z"], json!({"email": "z@x.com", "extra": [1]}));
        assert_eq!(all.keys().next().unwrap(), "/z", "key order kept");
    }
}
