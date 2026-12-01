//! The tray's own display preferences, persisted as `tray_settings.json`
//! under the backup root.
//!
//! Only display preferences and the auto-switch on/off choice live here.
//! Auto-switch *policy* (threshold, strategy, cooldown, …) is core config,
//! read and written through `cswap_core::settings` (the `autoswitch.*` keys),
//! so `cswap auto`, `cswap config` and the tray share one source of truth.
//!
//! The Python version's menu bar kept the same preferences in
//! `menubar_settings.json`. When the tray has no file of its own yet, it reads
//! that one once and writes its values into `tray_settings.json`; from then on
//! the old file is never read again, and it is left in place for the Python
//! menu bar.

use std::path::{Path, PathBuf};

use cswap_core::Env;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const SETTINGS_FILENAME: &str = "tray_settings.json";
/// The Python menu bar's settings file (`menubar.py`, `settings_path`).
pub const LEGACY_FILENAME: &str = "menubar_settings.json";

pub const REFRESH_CHOICES: [u64; 3] = [30, 60, 300];
pub const AUTO_THRESHOLD_CHOICES: [u32; 4] = [80, 90, 95, 98];
pub const TITLE_PCT_CHOICES: [&str; 4] = ["off", "5h", "7d", "both"];
pub const THEME_CHOICES: [&str; 3] = ["auto", "light", "dark"];

/// User-configurable tray and dashboard behaviour.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraySettings {
    /// Lead the title with the active account's alias or email local part.
    pub show_account_name: bool,
    /// Which windows' percentages the title shows: one of [`TITLE_PCT_CHOICES`].
    pub title_pct: String,
    /// Append per-model weekly limits (e.g. Fable) to the title.
    pub title_scoped: bool,
    /// Append the reset countdown of the first window the title shows.
    pub title_countdown: bool,
    /// Seconds between display refreshes: one of [`REFRESH_CHOICES`].
    pub refresh_interval: u64,
    /// Host the auto-switch engine (live) while the tray runs.
    pub auto_switch_enabled: bool,
    /// Dashboard theme: one of [`THEME_CHOICES`]; `auto` follows the system.
    pub theme: String,
    /// Check GitHub releases for a newer app on launch and every few hours
    /// ([`crate::update`]).
    pub check_for_updates: bool,
}

impl Default for TraySettings {
    fn default() -> Self {
        TraySettings {
            show_account_name: true,
            title_pct: "both".into(),
            title_scoped: false,
            title_countdown: true,
            refresh_interval: 60,
            auto_switch_enabled: false,
            theme: "auto".into(),
            check_for_updates: true,
        }
    }
}

/// Where the settings came from on load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `tray_settings.json`.
    Tray,
    /// Migrated from the Python menu bar's file (now written as the tray's).
    Migrated,
    /// Neither file exists: all defaults, nothing written.
    Defaults,
}

impl TraySettings {
    /// Build from a parsed JSON value, keeping defaults for anything missing,
    /// of the wrong type or outside its choices.
    ///
    /// The Python loader's rule (a value whose type does not match the field's
    /// default is dropped) plus a choice check, so a hand-edited file can never
    /// leave the title or the timer in a state no menu item names.
    pub fn from_value(raw: &Value) -> TraySettings {
        let mut out = TraySettings::default();
        let Value::Object(raw) = raw else {
            return out;
        };
        let get_bool = |key: &str| raw.get(key).and_then(Value::as_bool);
        let get_str = |key: &str, choices: &[&str]| {
            raw.get(key)
                .and_then(Value::as_str)
                .filter(|v| choices.contains(v))
                .map(str::to_owned)
        };
        if let Some(v) = get_bool("show_account_name") {
            out.show_account_name = v;
        }
        if let Some(v) = get_str("title_pct", &TITLE_PCT_CHOICES) {
            out.title_pct = v;
        }
        if let Some(v) = get_bool("title_scoped") {
            out.title_scoped = v;
        }
        if let Some(v) = get_bool("title_countdown") {
            out.title_countdown = v;
        }
        if let Some(v) = raw
            .get("refresh_interval")
            .and_then(Value::as_u64)
            .filter(|v| REFRESH_CHOICES.contains(v))
        {
            out.refresh_interval = v;
        }
        if let Some(v) = get_bool("auto_switch_enabled") {
            out.auto_switch_enabled = v;
        }
        if let Some(v) = get_str("theme", &THEME_CHOICES) {
            out.theme = v;
        }
        if let Some(v) = get_bool("check_for_updates") {
            out.check_for_updates = v;
        }
        out
    }

    /// Load from `path`; defaults for a missing or unreadable file.
    pub fn load(path: &Path) -> TraySettings {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|v| TraySettings::from_value(&v))
            .unwrap_or_default()
    }

    /// Write atomically: the tray and its dashboard both write this file, and
    /// a torn write would read back as all-defaults, turning auto-switch off
    /// without anyone touching it.
    pub fn save(&self, env: &Env, path: &Path) -> cswap_core::Result<()> {
        let Value::Object(map) = json!(self) else {
            unreachable!("a struct serializes to an object")
        };
        cswap_core::settings::atomic_write_json(env, path, &map)
    }

    /// Set one field from the dashboard (`key` is the field name). Returns an
    /// error naming the key when it is unknown or the value does not fit.
    pub fn set(&mut self, key: &str, value: &Value) -> Result<(), String> {
        let mut map: Map<String, Value> = match json!(self) {
            Value::Object(m) => m,
            _ => unreachable!(),
        };
        if !map.contains_key(key) {
            return Err(format!("unknown tray setting: {key}"));
        }
        map.insert(key.into(), value.clone());
        let next = TraySettings::from_value(&Value::Object(map));
        // from_value drops what does not fit; a dropped value shows as no change.
        let applied = json!(next).get(key) == Some(value);
        if !applied {
            return Err(format!("invalid value for {key}: {value}"));
        }
        *self = next;
        Ok(())
    }
}

pub fn settings_path(backup_dir: &Path) -> PathBuf {
    backup_dir.join(SETTINGS_FILENAME)
}

/// Load the tray's settings, migrating the Python menu bar's file the first
/// time (see the module doc). A failed migration write still returns the
/// migrated values; the next launch tries again.
pub fn load_or_migrate(env: &Env, backup_dir: &Path) -> (TraySettings, Origin) {
    let path = settings_path(backup_dir);
    if path.exists() {
        return (TraySettings::load(&path), Origin::Tray);
    }
    let legacy = backup_dir.join(LEGACY_FILENAME);
    if !legacy.exists() {
        return (TraySettings::default(), Origin::Defaults);
    }
    let settings = TraySettings::load(&legacy);
    if let Err(e) = settings.save(env, &path) {
        log::warn!(target: "cswap::tray", "could not write {}: {e}", path.display());
    }
    (settings, Origin::Migrated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cswap_core::Platform;

    fn sandbox() -> (tempfile::TempDir, Env, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let backup = env.home.join(".claude-swap-backup");
        std::fs::create_dir_all(&backup).unwrap();
        (tmp, env, backup)
    }

    #[test]
    fn defaults_match_the_python_menu_bar() {
        let s = TraySettings::default();
        assert!(s.show_account_name);
        assert_eq!(s.title_pct, "both");
        assert!(!s.title_scoped);
        assert_eq!(s.refresh_interval, 60);
        assert!(!s.auto_switch_enabled);
        assert_eq!(s.theme, "auto");
        assert!(s.check_for_updates);
    }

    #[test]
    fn wrong_types_and_unknown_choices_keep_defaults() {
        let s = TraySettings::from_value(&json!({
            "show_account_name": "yes",
            "title_pct": "everything",
            "refresh_interval": 45,
            "auto_switch_enabled": true,
            "theme": "sepia",
            "unknown": 1,
        }));
        assert!(s.show_account_name);
        assert_eq!(s.title_pct, "both");
        assert_eq!(s.refresh_interval, 60);
        assert!(s.auto_switch_enabled);
        assert_eq!(s.theme, "auto");
        assert_eq!(
            TraySettings::from_value(&json!([1])),
            TraySettings::default()
        );
    }

    #[test]
    fn migrates_the_menu_bar_file_once() {
        let (_tmp, env, backup) = sandbox();
        std::fs::write(
            backup.join(LEGACY_FILENAME),
            r#"{"show_account_name": false, "title_pct": "7d", "title_scoped": true,
                "refresh_interval": 300, "auto_switch_enabled": true}"#,
        )
        .unwrap();
        let (s, origin) = load_or_migrate(&env, &backup);
        assert_eq!(origin, Origin::Migrated);
        assert!(!s.show_account_name);
        assert_eq!(s.title_pct, "7d");
        assert!(s.title_scoped);
        assert_eq!(s.refresh_interval, 300);
        assert!(s.auto_switch_enabled);
        // Fields the menu bar never had keep their defaults.
        assert!(s.title_countdown);
        assert!(settings_path(&backup).exists());

        // A later change to the old file is not read again.
        std::fs::write(backup.join(LEGACY_FILENAME), r#"{"title_pct": "off"}"#).unwrap();
        let (again, origin) = load_or_migrate(&env, &backup);
        assert_eq!(origin, Origin::Tray);
        assert_eq!(again, s);
        // ...and the old file is left for the Python menu bar.
        assert!(backup.join(LEGACY_FILENAME).exists());
    }

    #[test]
    fn no_files_means_defaults_and_no_write() {
        let (_tmp, env, backup) = sandbox();
        let (s, origin) = load_or_migrate(&env, &backup);
        assert_eq!(origin, Origin::Defaults);
        assert_eq!(s, TraySettings::default());
        assert!(!settings_path(&backup).exists());
    }

    #[test]
    fn corrupt_tray_file_loads_defaults_without_migrating() {
        let (_tmp, env, backup) = sandbox();
        std::fs::write(settings_path(&backup), "{torn").unwrap();
        std::fs::write(backup.join(LEGACY_FILENAME), r#"{"title_pct": "off"}"#).unwrap();
        let (s, origin) = load_or_migrate(&env, &backup);
        assert_eq!(origin, Origin::Tray);
        assert_eq!(s, TraySettings::default());
    }

    #[test]
    fn save_round_trips() {
        let (_tmp, env, backup) = sandbox();
        let mut s = TraySettings::default();
        s.set("theme", &json!("dark")).unwrap();
        s.set("refresh_interval", &json!(30)).unwrap();
        s.set("check_for_updates", &json!(false)).unwrap();
        s.save(&env, &settings_path(&backup)).unwrap();
        assert_eq!(TraySettings::load(&settings_path(&backup)), s);
    }

    #[test]
    fn set_rejects_unknown_keys_and_bad_values() {
        let mut s = TraySettings::default();
        assert!(s.set("nope", &json!(true)).is_err());
        assert!(s.set("refresh_interval", &json!(45)).is_err());
        assert!(s.set("title_pct", &json!(5)).is_err());
        assert_eq!(s, TraySettings::default());
        s.set("title_pct", &json!("off")).unwrap();
        assert_eq!(s.title_pct, "off");
    }
}
