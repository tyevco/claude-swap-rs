//! Simple file-based cache: a JSON value stored with the time it was written.
//! Ports `cache.py`.
//!
//! A cache file is `{"timestamp": <epoch seconds, float>, "data": <value>}`,
//! written compactly as Python's `json.dumps` does, so the Python and Rust
//! builds read each other's files.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::fsutil::{self, WriteOptions};
use crate::oauth::epoch_secs;
use crate::{Env, Result, paths, pyjson};

/// `<backup_root>/cache`, where cswap keeps its cache files.
pub fn cache_dir(env: &Env) -> PathBuf {
    paths::backup_root(env).join("cache")
}

/// The stored `data` if the file exists, parses and was written less than
/// `ttl` seconds ago; `None` when it is missing, expired or invalid.
///
/// A cached JSON `null` comes back as `Some(Value::Null)`, so a caller can tell
/// "nothing cached" from a cached `None`.
pub fn read_cache(env: &Env, path: &Path, ttl: f64) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let raw: Value = serde_json::from_str(&text).ok()?;
    let obj = raw.as_object()?;
    let timestamp = obj.get("timestamp")?.as_f64()?;
    let data = obj.get("data")?;
    if epoch_secs(env.clock.now()) - timestamp < ttl {
        Some(data.clone())
    } else {
        None
    }
}

/// Write `data` with the current time, creating parent directories.
pub fn write_cache(env: &Env, path: &Path, data: &Value) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        env.check_write(parent)?;
        std::fs::create_dir_all(parent)?;
    }
    let mut obj = Map::new();
    let now = serde_json::Number::from_f64(epoch_secs(env.clock.now()))
        .map_or(Value::Null, Value::Number);
    obj.insert("timestamp".into(), now);
    obj.insert("data".into(), data.clone());
    let text = pyjson::dumps(&Value::Object(obj));
    fsutil::atomic_write_text(
        env,
        path,
        &text,
        WriteOptions {
            mode: 0o644,
            ..WriteOptions::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Platform;
    use serde_json::json;

    fn setup() -> (tempfile::TempDir, Env) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        (tmp, env)
    }

    fn now(env: &Env) -> f64 {
        epoch_secs(env.clock.now())
    }

    fn write_raw(path: &Path, timestamp: f64, data: Value) {
        std::fs::write(
            path,
            json!({"timestamp": timestamp, "data": data}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn returns_data_within_ttl() {
        let (tmp, env) = setup();
        let f = tmp.path().join("test.json");
        write_raw(&f, now(&env), json!({"key": "value"}));
        assert_eq!(read_cache(&env, &f, 60.0), Some(json!({"key": "value"})));
    }

    #[test]
    fn returns_missing_when_expired() {
        let (tmp, env) = setup();
        let f = tmp.path().join("test.json");
        write_raw(&f, now(&env) - 100.0, json!({"key": "value"}));
        assert_eq!(read_cache(&env, &f, 60.0), None);
    }

    #[test]
    fn returns_missing_for_missing_file() {
        let (tmp, env) = setup();
        assert_eq!(
            read_cache(&env, &tmp.path().join("nonexistent.json"), 60.0),
            None
        );
    }

    #[test]
    fn returns_missing_for_corrupt_json() {
        let (tmp, env) = setup();
        let f = tmp.path().join("test.json");
        std::fs::write(&f, "not valid json{{{").unwrap();
        assert_eq!(read_cache(&env, &f, 60.0), None);
    }

    #[test]
    fn returns_missing_for_wrong_shape() {
        let (tmp, env) = setup();
        let f = tmp.path().join("test.json");
        for text in [
            "[1, 2]",
            "\"x\"",
            "{\"data\": 1}",
            "{\"timestamp\": \"x\", \"data\": 1}",
        ] {
            std::fs::write(&f, text).unwrap();
            assert_eq!(read_cache(&env, &f, 60.0), None, "{text}");
        }
    }

    #[test]
    fn cached_none_is_distinguishable_from_miss() {
        let (tmp, env) = setup();
        let f = tmp.path().join("test.json");
        write_raw(&f, now(&env), Value::Null);
        assert_eq!(read_cache(&env, &f, 60.0), Some(Value::Null));
    }

    #[test]
    fn write_creates_file_and_parent_dirs() {
        let (tmp, env) = setup();
        let f = tmp.path().join("sub").join("dir").join("test.json");
        write_cache(&env, &f, &json!({"key": "value"})).unwrap();
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(raw["data"], json!({"key": "value"}));
        assert!(raw["timestamp"].is_f64());
    }

    #[test]
    fn write_is_python_compact_json() {
        let (tmp, env) = setup();
        let f = tmp.path().join("test.json");
        write_cache(&env, &f, &json!("0.4.0")).unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.starts_with("{\"timestamp\": "), "{text}");
        assert!(text.ends_with(", \"data\": \"0.4.0\"}"), "{text}");
    }

    #[test]
    fn roundtrip() {
        let (tmp, env) = setup();
        let f = tmp.path().join("test.json");
        let data = json!({"accounts": [1, 2, 3], "nested": {"a": true}});
        write_cache(&env, &f, &data).unwrap();
        assert_eq!(read_cache(&env, &f, 60.0), Some(data));
    }

    #[test]
    fn cache_dir_is_under_backup_root() {
        let (_tmp, env) = setup();
        assert_eq!(cache_dir(&env), paths::backup_root(&env).join("cache"));
    }
}
