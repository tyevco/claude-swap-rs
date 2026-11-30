//! Ports `tests/test_settings.py`.

use super::*;
use crate::Platform;
use serde_json::json;
use std::cell::RefCell;
use std::sync::Once;

struct Fx {
    _tmp: tempfile::TempDir,
    env: Env,
    root: PathBuf,
}

fn fx() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::sandbox(tmp.path(), Platform::Linux);
    let root = tmp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    Fx {
        _tmp: tmp,
        env,
        root,
    }
}

impl Fx {
    fn write(&self, text: &str) {
        std::fs::write(settings_path(&self.root), text).unwrap();
    }
    fn write_json(&self, v: Value) {
        self.write(&v.to_string());
    }
    fn local(&self) -> PathBuf {
        self.root.join(LOCAL_SETTINGS_FILENAME)
    }
    fn raw(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(settings_path(&self.root)).unwrap()).unwrap()
    }
    fn raw_local(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.local()).unwrap()).unwrap()
    }
    fn set(&self, key: &str, value: &str) -> Result<SettingValue> {
        set_setting(&self.env, &self.root, key, value)
    }
    fn unset(&self, key: &str) -> bool {
        unset_setting(&self.env, &self.root, key).unwrap()
    }
    fn load(&self) -> AutoSwitchSettings {
        load_settings(&self.root)
    }
}

fn config_err(r: Result<SettingValue>) -> String {
    match r {
        Err(Error::Config(m)) => m,
        other => panic!("expected a config error, got {other:?}"),
    }
}

// --- log capture ---

struct Capture;
static CAPTURE: Capture = Capture;
static INIT: Once = Once::new();
thread_local! {
    static LINES: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        if r.level() <= log::Level::Warn {
            LINES.with(|l| {
                if let Some(v) = l.borrow_mut().as_mut() {
                    v.push(r.args().to_string());
                }
            });
        }
    }
    fn flush(&self) {}
}

/// Warnings logged on this thread while `f` runs.
fn warnings(f: impl FnOnce()) -> Vec<String> {
    INIT.call_once(|| {
        let _ = log::set_logger(&CAPTURE);
        log::set_max_level(log::LevelFilter::Warn);
    });
    LINES.with(|l| *l.borrow_mut() = Some(Vec::new()));
    f();
    LINES.with(|l| l.borrow_mut().take().unwrap_or_default())
}

fn settings_warnings(f: impl FnOnce()) -> Vec<String> {
    warnings(f)
        .into_iter()
        .filter(|m| m.starts_with("settings.json:"))
        .collect()
}

// --- load ---

#[test]
fn missing_corrupt_or_non_object_file_gives_defaults() {
    let f = fx();
    assert_eq!(f.load(), AutoSwitchSettings::default());
    f.write("{not json");
    assert_eq!(f.load(), AutoSwitchSettings::default());
    f.write("[1, 2]");
    assert_eq!(f.load(), AutoSwitchSettings::default());
}

#[test]
fn partial_section_fills_defaults() {
    let f = fx();
    f.write_json(json!({"schemaVersion": 1, "autoswitch": {"threshold": 80}}));
    let loaded = f.load();
    assert_eq!(loaded.threshold, 80.0);
    assert_eq!(
        loaded.interval_seconds,
        AutoSwitchSettings::default().interval_seconds
    );
}

#[test]
fn values_are_clamped() {
    let f = fx();
    f.write_json(json!({"autoswitch": {
        "threshold": 200, "intervalSeconds": 1, "hysteresisPct": -5, "unhealthyTicks": 0,
    }}));
    let loaded = f.load();
    assert_eq!(loaded.threshold, 99.9);
    assert_eq!(loaded.interval_seconds, 15.0);
    assert_eq!(loaded.hysteresis_pct, 0.0);
    assert_eq!(loaded.unhealthy_ticks, 1);
}

#[test]
fn bad_types_fall_back_to_defaults() {
    let f = fx();
    f.write_json(json!({"autoswitch": {"threshold": "high", "includeApiKeyAccounts": 1}}));
    let loaded = f.load();
    assert_eq!(loaded.threshold, AutoSwitchSettings::default().threshold);
    assert!(loaded.include_api_key_accounts);
}

#[test]
fn quoted_bools_are_read_by_their_word() {
    let f = fx();
    for (word, expected) in [("false", false), ("TRUE", true), ("maybe", false)] {
        f.write_json(json!({"autoswitch": {"includeApiKeyAccounts": word}}));
        assert_eq!(f.load().include_api_key_accounts, expected, "{word}");
    }
}

#[test]
fn strategies() {
    let f = fx();
    f.write_json(json!({"autoswitch": {"strategy": "chaos"}}));
    assert_eq!(f.load().strategy, "best");
    f.write_json(json!({"autoswitch": {"strategy": "consume-first"}}));
    assert_eq!(f.load().strategy, "consume-first");
    std::fs::remove_file(settings_path(&f.root)).unwrap();
    f.set("autoswitch.strategy", "consume-first").unwrap();
    assert_eq!(f.load().strategy, "consume-first");
}

// --- save ---

#[test]
fn save_roundtrip() {
    let f = fx();
    let custom = AutoSwitchSettings {
        threshold: 85.0,
        cooldown_seconds: 60.0,
        ..AutoSwitchSettings::default()
    };
    save_settings(&f.env, &f.root, &custom).unwrap();
    assert_eq!(f.load(), custom);
}

#[test]
fn unknown_keys_survive_save_in_place() {
    let f = fx();
    f.write_json(json!({
        "schemaVersion": 1,
        "futureSection": {"x": 1},
        "autoswitch": {"threshold": 80, "futureKnob": true},
        "last": 1,
    }));
    let custom = AutoSwitchSettings {
        threshold: 70.0,
        ..AutoSwitchSettings::default()
    };
    save_settings(&f.env, &f.root, &custom).unwrap();
    let raw = f.raw();
    assert_eq!(raw["futureSection"], json!({"x": 1}));
    assert_eq!(raw["autoswitch"]["futureKnob"], json!(true));
    assert_eq!(raw["autoswitch"]["threshold"], json!(70.0));
    let keys: Vec<_> = raw.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        ["schemaVersion", "futureSection", "autoswitch", "last"]
    );
}

#[cfg(unix)]
#[test]
fn file_mode_is_0600() {
    use std::os::unix::fs::PermissionsExt;
    let f = fx();
    save_settings(&f.env, &f.root, &AutoSwitchSettings::default()).unwrap();
    let mode = std::fs::metadata(settings_path(&f.root))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

// --- ui ---

#[test]
fn ui_theme() {
    let f = fx();
    assert_eq!(load_ui_settings(&f.root), UiSettings::default());
    for (theme, expected) in [("auto", "auto"), ("light", "light"), ("purple", "auto")] {
        f.write_json(json!({"ui": {"theme": theme}}));
        assert_eq!(load_ui_settings(&f.root).theme, expected);
    }
}

#[test]
fn set_and_unset_ui_theme() {
    let f = fx();
    assert_eq!(
        f.set("ui.theme", "light").unwrap(),
        SettingValue::Str("light".into())
    );
    assert_eq!(
        f.raw(),
        json!({"schemaVersion": 1, "ui": {"theme": "light"}})
    );
    assert!(f.unset("ui.theme"));
    assert!(f.raw().get("ui").is_none());
    assert!(config_err(f.set("ui.theme", "purple")).contains("dark, light"));
}

#[test]
fn org_tag_defaults_auto_round_trips_and_ignores_bad_values() {
    let f = fx();
    assert_eq!(load_ui_settings(&f.root).org_tag, "auto");
    f.set("ui.orgTag", "off").unwrap();
    assert_eq!(load_ui_settings(&f.root).org_tag, "off");
    assert!(config_err(f.set("ui.orgTag", "sometimes")).contains("auto, on, off"));
    f.write_json(json!({"ui": {"orgTag": "no", "theme": "light"}}));
    assert_eq!(
        load_ui_settings(&f.root),
        UiSettings {
            theme: "light".into(),
            ..UiSettings::default()
        }
    );
    f.write_json(json!({"ui": {"orgTag": "on", "theme": "purple"}}));
    assert_eq!(
        load_ui_settings(&f.root),
        UiSettings {
            org_tag: "on".into(),
            ..UiSettings::default()
        }
    );
}

// --- run ---

#[test]
fn run_settings() {
    let f = fx();
    assert_eq!(
        load_run_settings(&f.root),
        RunSettings {
            share_history: true
        }
    );
    assert_eq!(explicit_share_history(&f.root), None);
    f.write_json(json!({"run": {"shareHistory": false}}));
    assert!(!load_run_settings(&f.root).share_history);
    // "no" is truthy as a string and falsy in intent: neither is taken.
    f.write_json(json!({"run": {"shareHistory": "no"}}));
    assert!(load_run_settings(&f.root).share_history);
    assert_eq!(explicit_share_history(&f.root), None);
}

#[test]
fn explicit_share_history_is_the_one_in_the_file() {
    for chosen in [true, false] {
        let f = fx();
        f.set("run.shareHistory", &chosen.to_string()).unwrap();
        assert_eq!(explicit_share_history(&f.root), Some(chosen));
        assert_eq!(load_run_settings(&f.root).share_history, chosen);
    }
    let f = fx();
    f.set("run.shareHistory", "false").unwrap();
    assert!(f.unset("run.shareHistory"));
    assert_eq!(explicit_share_history(&f.root), None);
    assert!(load_run_settings(&f.root).share_history);
    assert_eq!(
        f.set("run.shareHistory", "true").unwrap(),
        SettingValue::Bool(true)
    );
    assert_eq!(
        f.raw(),
        json!({"schemaVersion": 1, "run": {"shareHistory": true}})
    );
}

// --- updates ---

#[test]
fn update_settings() {
    let f = fx();
    assert!(load_update_settings(&f.root).check);
    f.write_json(json!({"updates": {"check": false}}));
    assert!(!load_update_settings(&f.root).check);
    f.write_json(json!({"updates": {"check": "false"}}));
    assert!(load_update_settings(&f.root).check);
}

#[test]
fn set_and_unset_updates_check() {
    let f = fx();
    assert_eq!(
        f.set("updates.check", "false").unwrap(),
        SettingValue::Bool(false)
    );
    assert_eq!(
        f.raw(),
        json!({"schemaVersion": 1, "updates": {"check": false}})
    );
    assert!(!load_update_settings(&f.root).check);
    assert!(f.unset("updates.check"));
    assert!(f.raw().get("updates").is_none());
}

// --- usage ---

#[test]
fn usage_settings() {
    let f = fx();
    assert_eq!(load_usage_settings(&f.root), UsageSettings::default());
    f.write_json(json!({"usage": {"headerProbe": true}}));
    assert!(load_usage_settings(&f.root).header_probe);
    f.write_json(json!({"usage": {"headerProbe": "true"}}));
    assert!(!load_usage_settings(&f.root).header_probe);
}

#[test]
fn set_and_unset_usage_keys() {
    let f = fx();
    f.set("usage.headerProbe", "true").unwrap();
    assert_eq!(
        f.raw(),
        json!({"schemaVersion": 1, "usage": {"headerProbe": true}})
    );
    assert_eq!(
        load_usage_settings(&f.root),
        UsageSettings {
            header_probe: true,
            ..UsageSettings::default()
        }
    );
    f.set("usage.fableProbe", "true").unwrap();
    assert!(load_usage_settings(&f.root).fable_probe);
    assert!(f.unset("usage.fableProbe"));
    assert!(!load_usage_settings(&f.root).fable_probe);
    assert!(f.unset("usage.headerProbe"));
    assert!(!load_usage_settings(&f.root).header_probe);
    f.set("usage.requestLog", "true").unwrap();
    assert_eq!(
        load_usage_settings(&f.root),
        UsageSettings {
            request_log: true,
            ..UsageSettings::default()
        }
    );
}

#[test]
fn a_non_bool_usage_key_does_not_take_the_other_one_down() {
    let f = fx();
    f.write_json(json!({"usage": {"headerProbe": true, "fableProbe": "yes"}}));
    let mut loaded = UsageSettings::default();
    let logged = warnings(|| loaded = load_usage_settings(&f.root));
    assert_eq!(
        loaded,
        UsageSettings {
            header_probe: true,
            ..UsageSettings::default()
        }
    );
    assert!(
        logged
            .iter()
            .any(|m| m.contains("usage.fableProbe must be true or false")),
        "{logged:?}"
    );
}

// --- specs ---

#[test]
fn registry_defaults_match_the_structs() {
    let rows = effective_settings(&fx().root);
    for (spec, value, is_set) in rows {
        assert_eq!(value, spec.default(), "{}", spec.dotted());
        assert!(!is_set);
    }
    let auto = AutoSwitchSettings::default();
    for spec in specs_in("autoswitch") {
        assert_eq!(auto.get(spec.field), spec.default());
    }
    assert_eq!(SETTING_SPECS.len(), 16);
}

// --- set / unset ---

#[test]
fn set_writes_minimal_file() {
    let f = fx();
    assert_eq!(
        f.set("autoswitch.threshold", "80").unwrap(),
        SettingValue::Float(80.0)
    );
    assert_eq!(
        f.raw(),
        json!({"schemaVersion": 1, "autoswitch": {"threshold": 80.0}})
    );
    let text = std::fs::read_to_string(settings_path(&f.root)).unwrap();
    assert_eq!(
        text,
        "{\n  \"schemaVersion\": 1,\n  \"autoswitch\": {\n    \"threshold\": 80.0\n  }\n}"
    );
}

#[test]
fn set_int_kind_coerces_and_rejects_floats() {
    let f = fx();
    assert_eq!(
        f.set("autoswitch.unhealthyTicks", "5").unwrap(),
        SettingValue::Int(5)
    );
    assert!(config_err(f.set("autoswitch.unhealthyTicks", "3.5")).contains("integer"));
    assert!(config_err(f.set("autoswitch.unhealthyTicks", "1000")).contains("between 1 and 100"));
}

#[test]
fn set_rejects_out_of_range_without_writing() {
    let f = fx();
    for v in ["200", "39.9", "nan", "inf"] {
        assert!(config_err(f.set("autoswitch.threshold", v)).contains("between 40 and 99.9"));
    }
    assert!(!settings_path(&f.root).exists());
    assert_eq!(
        f.set("autoswitch.threshold", "40").unwrap(),
        SettingValue::Float(40.0)
    );
    assert_eq!(f.load().threshold, 40.0);
}

#[test]
fn set_rejects_unknown_key() {
    let msg = config_err(fx().set("autoswitch.bogus", "1"));
    assert!(
        msg.starts_with("unknown setting 'autoswitch.bogus'\nValid keys: autoswitch.threshold, ")
    );
}

#[test]
fn string_kind() {
    let f = fx();
    assert_eq!(
        f.set("autoswitch.model", "Fable").unwrap(),
        SettingValue::Str("Fable".into())
    );
    assert_eq!(f.raw()["autoswitch"]["model"], json!("Fable"));
    assert_eq!(f.load().model.as_deref(), Some("Fable"));
    let f = fx();
    assert!(config_err(f.set("autoswitch.model", "   ")).contains("unset"));
    assert!(!settings_path(&f.root).exists());
    f.write_json(json!({"autoswitch": {"model": 123}}));
    assert_eq!(f.load().model, None);
}

#[test]
fn set_reads_bool_words_strictly() {
    let f = fx();
    assert_eq!(
        f.set("autoswitch.includeApiKeyAccounts", "FALSE").unwrap(),
        SettingValue::Bool(false)
    );
    assert!(
        config_err(f.set("autoswitch.includeApiKeyAccounts", "falsy")).contains("true or false")
    );
}

#[test]
fn set_on_corrupt_file_fails_and_preserves_it() {
    let f = fx();
    f.write("{not json");
    assert!(config_err(f.set("autoswitch.threshold", "80")).contains("not valid JSON"));
    assert_eq!(
        std::fs::read_to_string(settings_path(&f.root)).unwrap(),
        "{not json"
    );
    f.write("[1]");
    assert!(config_err(f.set("autoswitch.threshold", "80")).contains("not a JSON object"));
}

#[test]
fn unset_behaviour() {
    let f = fx();
    assert!(!f.unset("autoswitch.threshold"));
    assert!(!settings_path(&f.root).exists());
    f.set("autoswitch.threshold", "80").unwrap();
    assert!(f.unset("autoswitch.threshold"));
    assert!(f.raw().get("autoswitch").is_none());
    f.write_json(json!({"autoswitch": {"threshold": 80}}));
    assert!(f.unset("autoswitch.threshold"));
    assert_eq!(f.raw()["schemaVersion"], json!(1));
}

// --- effective ---

#[test]
fn presence_not_value_equality_marks_set() {
    let f = fx();
    f.set("autoswitch.threshold", "90").unwrap();
    let rows = effective_settings(&f.root);
    let by_key = |k: &str| rows.iter().find(|r| r.0.dotted() == k).unwrap().2;
    assert!(by_key("autoswitch.threshold"));
    assert!(!by_key("autoswitch.intervalSeconds"));
}

// --- unrecognized keys ---

fn uk(d: &str, s: Option<&str>) -> UnrecognizedKey {
    UnrecognizedKey::new(d, s)
}

#[test]
fn typoed_keys_are_named_with_the_key_they_resemble() {
    let f = fx();
    f.write_json(json!({
        "schemaVersion": 1,
        "autoswitch": {"threshold": 98.0, "hysteresisPCT": 5, "cooldownSecond": 600},
    }));
    assert_eq!(
        unrecognized_keys(&f.root),
        [
            uk("autoswitch.hysteresisPCT", Some("autoswitch.hysteresisPct")),
            uk(
                "autoswitch.cooldownSecond",
                Some("autoswitch.cooldownSeconds")
            ),
        ]
    );
    let loaded = f.load();
    assert_eq!(loaded.threshold, 98.0);
    assert_eq!(loaded.hysteresis_pct, 10.0);
    assert_eq!(loaded.cooldown_seconds, 300.0);
}

#[test]
fn mistyped_section_is_named() {
    let f = fx();
    f.write_json(json!({"autoSwitch": {"threshold": 70}}));
    assert_eq!(
        unrecognized_keys(&f.root),
        [uk("autoSwitch", Some("autoswitch"))]
    );
    assert_eq!(f.load(), AutoSwitchSettings::default());
}

#[test]
fn unrelated_key_gets_no_suggestion() {
    let f = fx();
    f.write_json(json!({
        "futureSection": {"x": 1},
        "autoswitch": {"graceSeconds": 30},
        "ui": {"font": "mono"},
    }));
    assert_eq!(
        unrecognized_keys(&f.root),
        [
            uk("futureSection", None),
            uk("autoswitch.graceSeconds", None),
            uk("ui.font", None),
        ]
    );
}

#[test]
fn suggestion_only_for_a_near_miss() {
    let f = fx();
    for (written, meant) in [
        ("Strategy", Some("strategy")),
        ("treshold", Some("threshold")),
        ("models", Some("model")),
        ("weekly_threshold", Some("weeklyThreshold")),
        ("interval", Some("intervalSeconds")),
        ("cooldown", Some("cooldownSeconds")),
        ("hysteresis", Some("hysteresisPct")),
        ("graceSeconds", None),
        ("holdSeconds", None),
        ("maxThreshold", None),
        ("order", None),
        ("th", None),
    ] {
        f.write_json(json!({"autoswitch": {written: 1}}));
        let found = unrecognized_keys(&f.root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].dotted, format!("autoswitch.{written}"));
        assert_eq!(
            found[0].suggestion,
            meant.map(|m| format!("autoswitch.{m}")),
            "{written}"
        );
    }
}

#[test]
fn setting_written_flat_at_the_top_level_is_told_where_it_belongs() {
    let f = fx();
    f.write_json(json!({"autoswitch.threshold": 80}));
    let found = unrecognized_keys(&f.root);
    assert_eq!(
        found,
        [uk("autoswitch.threshold", Some("autoswitch.threshold"))]
    );
    assert_eq!(
        found[0].describe(),
        "'autoswitch.threshold' is not a key this version reads, so it has \
         no effect; it belongs inside 'autoswitch' as 'threshold'"
    );
    assert_eq!(f.load(), AutoSwitchSettings::default());
}

#[test]
fn key_is_quoted_so_stray_whitespace_shows() {
    let f = fx();
    f.write_json(json!({"autoswitch": {"threshold ": 80, "a\nb": 1}}));
    let found = unrecognized_keys(&f.root);
    let spaced = found[0].describe();
    let broken = found[1].describe();
    assert!(spaced.starts_with("'autoswitch.threshold ' is not a key"));
    assert!(spaced.ends_with("did you mean autoswitch.threshold?"));
    assert!(!broken.contains('\n'));
    assert!(broken.starts_with("'autoswitch.a\\nb'"));
}

#[test]
fn every_registered_key_is_recognized() {
    let f = fx();
    let mut raw = json!({"schemaVersion": 1});
    for spec in SETTING_SPECS {
        raw[spec.section][spec.json_key] = spec.default().to_json();
    }
    f.write_json(raw);
    assert_eq!(unrecognized_keys(&f.root), []);
}

#[test]
fn missing_corrupt_or_empty_file_reports_nothing() {
    let f = fx();
    assert_eq!(unrecognized_keys(&f.root), []);
    for content in ["{not json", "[1, 2]", "{}", "{\"autoswitch\": \"best\"}"] {
        f.write(content);
        assert_eq!(unrecognized_keys(&f.root), [], "{content}");
    }
}

#[test]
fn log_names_each_ignored_key() {
    let f = fx();
    f.write_json(json!({"autoswitch": {"hysteresisPCT": 5, "futureKnob": true}}));
    assert_eq!(
        settings_warnings(|| log_unrecognized_keys(&f.root)),
        [
            "settings.json: 'autoswitch.hysteresisPCT' is not a key this version \
             reads, so it has no effect; did you mean autoswitch.hysteresisPct?",
            "settings.json: 'autoswitch.futureKnob' is not a key this version \
             reads, so it has no effect",
        ]
    );
}

#[test]
fn loading_does_not_log_ignored_keys() {
    let f = fx();
    f.write_json(json!({"autoswitch": {"hysteresisPCT": 5}, "ui": {"them": "dark"}}));
    let logged = settings_warnings(|| {
        f.load();
        load_ui_settings(&f.root);
        load_run_settings(&f.root);
        load_update_settings(&f.root);
        load_usage_settings(&f.root);
        effective_settings(&f.root);
    });
    assert!(logged.is_empty(), "{logged:?}");
}

// --- merged_with_cli ---

#[test]
fn merged_with_cli_overlays_and_clamps() {
    let base = AutoSwitchSettings {
        threshold: 80.0,
        cooldown_seconds: 10.0,
        ..AutoSwitchSettings::default()
    };
    assert_eq!(merged_with_cli(&base, &CliOverrides::default()), base);
    let merged = merged_with_cli(
        &base,
        &CliOverrides {
            threshold: Some(60.0),
            interval: Some(30.0),
            ..CliOverrides::default()
        },
    );
    assert_eq!(
        (
            merged.threshold,
            merged.interval_seconds,
            merged.cooldown_seconds
        ),
        (60.0, 30.0, 10.0)
    );
    let d = AutoSwitchSettings::default();
    let one = |o: CliOverrides| merged_with_cli(&d, &o);
    assert_eq!(
        one(CliOverrides {
            interval: Some(1.0),
            ..Default::default()
        })
        .interval_seconds,
        15.0
    );
    assert!(
        one(CliOverrides {
            include_api_key_accounts: Some(true),
            ..Default::default()
        })
        .include_api_key_accounts
    );
    assert_eq!(
        one(CliOverrides {
            model: Some("Fable".into()),
            ..Default::default()
        })
        .model
        .as_deref(),
        Some("Fable")
    );
    assert_eq!(
        one(CliOverrides {
            strategy: Some("consume-first".into()),
            ..Default::default()
        })
        .strategy,
        "consume-first"
    );
}

// --- atomic_write_json through symlinks ---

#[cfg(unix)]
mod symlinks {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn write_preserves_the_link_and_updates_the_target() {
        let f = fx();
        let repo = f.root.join("repo");
        let live = f.root.join("live");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&live).unwrap();
        let tracked = repo.join("settings.json");
        std::fs::write(&tracked, "{\"tracked\": true}").unwrap();
        let link = live.join("settings.json");
        symlink(&tracked, &link).unwrap();
        std::fs::set_permissions(&repo, std::fs::Permissions::from_mode(0o755)).unwrap();

        atomic_write_json(&f.env, &link, &obj(json!({"written": "through"}))).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        let back: Value =
            serde_json::from_str(&std::fs::read_to_string(&tracked).unwrap()).unwrap();
        assert_eq!(back, json!({"written": "through"}));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&repo), 0o755, "foreign dir untouched");
        assert_eq!(mode(&live), 0o700, "our dir hardened");
        assert_eq!(mode(&tracked), 0o600, "file still 0600");
        // No temp left beside either side.
        assert_eq!(std::fs::read_dir(&repo).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(&live).unwrap().count(), 1);
    }

    #[test]
    fn dangling_link_writes_where_it_points() {
        let f = fx();
        let target = f.root.join("elsewhere.json");
        let link = f.root.join("settings.json");
        symlink(&target, &link).unwrap();
        atomic_write_json(&f.env, &link, &obj(json!({"dangling": "ok"}))).unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        let back: Value = serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(back, json!({"dangling": "ok"}));
    }

    #[test]
    fn a_dangling_local_link_still_takes_the_write() {
        let f = fx();
        symlink(f.root.join("gone").join("x"), f.local()).unwrap();
        assert_eq!(settings_write_path(&f.root), f.local());
    }
}

#[test]
fn plain_file_write() {
    let f = fx();
    let p = f.root.join("sub").join("settings.json");
    atomic_write_json(&f.env, &p, json!({"plain": 1}).as_object().unwrap()).unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\n  \"plain\": 1\n}");
}

#[test]
fn writes_ensure_ascii_like_python() {
    assert_eq!(
        dumps_python(&json!({"k": "é😀\u{7f}\n\"", "e": {}, "a": [1, 2.5]})),
        "{\n  \"k\": \"\\u00e9\\ud83d\\ude00\\u007f\\n\\\"\",\n  \"e\": {},\n  \"a\": [\n    1,\n    2.5\n  ]\n}"
    );
}

#[test]
fn writes_outside_the_sandbox_are_refused() {
    let f = fx();
    let outside = tempfile::tempdir().unwrap();
    let err = set_setting(&f.env, outside.path(), "autoswitch.threshold", "80").unwrap_err();
    assert!(matches!(err, Error::OutsideSandbox(_)));
}

// --- weekly threshold ---

#[test]
fn weekly_threshold_load() {
    let f = fx();
    assert_eq!(AutoSwitchSettings::default().weekly_threshold, None);
    assert_eq!(f.load().weekly_threshold, None);
    for (raw, expected) in [
        ("97", Some(97.0)),
        ("970", Some(99.9)),
        ("10", Some(50.0)),
        ("\"banana\"", None),
        ("null", None),
    ] {
        f.write(&format!(
            "{{\"autoswitch\": {{\"weeklyThreshold\": {raw}}}}}"
        ));
        assert_eq!(f.load().weekly_threshold, expected, "{raw}");
    }
}

#[test]
fn non_finite_numbers_fall_back_to_defaults_and_keep_the_rest() {
    let f = fx();
    for literal in ["NaN", "Infinity", "-Infinity", "1e400"] {
        f.write(&format!(
            "{{\"autoswitch\": {{\"threshold\": {literal}, \"weeklyThreshold\": {literal}, \
             \"cooldownSeconds\": 7, \"model\": \"NaN Infinity\"}}}}"
        ));
        let loaded = f.load();
        assert_eq!(loaded.threshold, 90.0, "{literal}");
        assert_eq!(loaded.weekly_threshold, None);
        assert_eq!(loaded.cooldown_seconds, 7.0);
        assert_eq!(loaded.model.as_deref(), Some("NaN Infinity"));
    }
}

#[test]
fn an_integer_too_large_for_a_float_still_clamps() {
    let f = fx();
    let huge = format!("1{}", "0".repeat(400));
    f.write(&format!(
        "{{\"autoswitch\": {{\"threshold\": {huge}, \"weeklyThreshold\": -{huge}}}}}"
    ));
    let loaded = f.load();
    assert_eq!(
        (loaded.threshold, loaded.weekly_threshold),
        (99.9, Some(50.0))
    );
}

#[test]
fn weekly_threshold_set_validates_loudly_and_unset_clears() {
    let f = fx();
    assert!(config_err(f.set("autoswitch.weeklyThreshold", "970")).contains("between 50 and 99.9"));
    let msg = config_err(f.set("autoswitch.weeklyThreshold", "banana"));
    assert!(
        msg.contains("expects a number") && msg.contains("config unset"),
        "{msg}"
    );
    assert!(!settings_path(&f.root).exists());
    f.set("autoswitch.weeklyThreshold", "97").unwrap();
    assert_eq!(f.load().weekly_threshold, Some(97.0));
    assert!(f.unset("autoswitch.weeklyThreshold"));
    assert_eq!(f.load().weekly_threshold, None);
    // A weekly line below the 5h line is a legitimate reserve policy.
    f.set("autoswitch.threshold", "90").unwrap();
    f.set("autoswitch.weeklyThreshold", "80").unwrap();
    let loaded = f.load();
    assert_eq!(
        (loaded.threshold, loaded.weekly_threshold),
        (90.0, Some(80.0))
    );
}

#[test]
fn weekly_threshold_cli_override_and_anchor() {
    let base = AutoSwitchSettings {
        weekly_threshold: Some(95.0),
        ..AutoSwitchSettings::default()
    };
    let merged = merged_with_cli(
        &base,
        &CliOverrides {
            weekly_threshold: Some(97.0),
            ..Default::default()
        },
    );
    assert_eq!(merged.weekly_threshold, Some(97.0));
    let base = AutoSwitchSettings {
        threshold: 90.0,
        weekly_threshold: Some(97.0),
        ..AutoSwitchSettings::default()
    };
    let merged = merged_with_cli(
        &base,
        &CliOverrides {
            threshold: Some(85.0),
            ..Default::default()
        },
    );
    assert_eq!(
        (merged.threshold, merged.weekly_threshold),
        (85.0, Some(97.0))
    );
    let merged = merged_with_cli(
        &AutoSwitchSettings::default(),
        &CliOverrides {
            weekly_threshold: Some(970.0),
            ..Default::default()
        },
    );
    assert_eq!(merged.weekly_threshold, Some(99.9));
}

// --- local overlay ---

#[test]
fn without_an_overlay_nothing_creates_one() {
    let f = fx();
    assert_eq!(settings_write_path(&f.root), settings_path(&f.root));
    f.set("autoswitch.threshold", "80").unwrap();
    assert!(!f.local().exists());
    assert_eq!(f.raw()["autoswitch"], json!({"threshold": 80.0}));
}

#[test]
fn reads_see_local_over_base() {
    for (base, local, merged) in [
        (
            json!({"a": {"k": 1, "j": 2}}),
            json!({"a": {"k": 3}}),
            json!({"a": {"k": 3, "j": 2}}),
        ),
        (
            json!({"x": [1], "y": 1}),
            json!({"x": [2]}),
            json!({"x": [2], "y": 1}),
        ),
        (json!({"a": {"k": 1}}), json!({"a": 5}), json!({"a": 5})),
        (json!({}), json!({"a": {"k": 1}}), json!({"a": {"k": 1}})),
    ] {
        let f = fx();
        f.write_json(base);
        std::fs::write(f.local(), local.to_string()).unwrap();
        assert_eq!(Value::Object(read_raw(&settings_path(&f.root))), merged);
    }
}

#[test]
fn with_an_overlay_writes_go_to_it_alone() {
    for use_save in [false, true] {
        let f = fx();
        f.write_json(json!({"autoswitch": {"threshold": 80}}));
        let before = std::fs::read(settings_path(&f.root)).unwrap();
        std::fs::write(f.local(), "{}").unwrap();
        assert_eq!(settings_write_path(&f.root), f.local());
        if use_save {
            let s = AutoSwitchSettings {
                threshold: 70.0,
                ..AutoSwitchSettings::default()
            };
            save_settings(&f.env, &f.root, &s).unwrap();
        } else {
            f.set("autoswitch.threshold", "70").unwrap();
        }
        assert_eq!(std::fs::read(settings_path(&f.root)).unwrap(), before);
        assert_eq!(f.raw_local()["autoswitch"]["threshold"], json!(70.0));
        assert_eq!(f.load().threshold, 70.0);
    }
}

#[test]
fn unset_with_an_overlay_shows_the_base_value() {
    let f = fx();
    let before = json!({"autoswitch": {"threshold": 80}}).to_string();
    f.write(&before);
    std::fs::write(
        f.local(),
        json!({"autoswitch": {"threshold": 70}}).to_string(),
    )
    .unwrap();
    assert!(f.unset("autoswitch.threshold"));
    assert!(f.raw_local().get("autoswitch").is_none());
    assert_eq!(
        std::fs::read_to_string(settings_path(&f.root)).unwrap(),
        before
    );
    let rows = effective_settings(&f.root);
    let row = rows
        .iter()
        .find(|r| r.0.dotted() == "autoswitch.threshold")
        .unwrap();
    assert_eq!((&row.1, row.2), (&SettingValue::Float(80.0), true));
}

#[test]
fn unset_of_a_key_only_the_base_sets_writes_nothing() {
    let f = fx();
    f.write_json(json!({"autoswitch": {"threshold": 80}}));
    std::fs::write(f.local(), "{}").unwrap();
    assert!(!f.unset("autoswitch.threshold"));
    assert_eq!(std::fs::read_to_string(f.local()).unwrap(), "{}");
}

#[test]
fn a_bool_equal_to_the_base_literal_still_lands() {
    let f = fx();
    f.write_json(json!({"usage": {"headerProbe": 1}}));
    std::fs::write(f.local(), "{}").unwrap();
    let value = f.set("usage.headerProbe", "true").unwrap();
    assert_eq!(value, SettingValue::Bool(true));
    assert_eq!(f.raw_local()["usage"]["headerProbe"], json!(true));
    let rows = effective_settings(&f.root);
    let row = rows
        .iter()
        .find(|r| r.0.dotted() == "usage.headerProbe")
        .unwrap();
    assert_eq!(row.1, value);
}

#[test]
fn an_empty_local_file_is_an_empty_overlay() {
    for body in ["", " \n"] {
        let f = fx();
        f.write_json(json!({"autoswitch": {"threshold": 80}}));
        let before = std::fs::read(settings_path(&f.root)).unwrap();
        std::fs::write(f.local(), body).unwrap();
        let logged = warnings(|| assert_eq!(f.load().threshold, 80.0));
        assert!(logged.is_empty(), "{logged:?}");
        f.set("autoswitch.threshold", "70").unwrap();
        assert_eq!(f.raw_local()["autoswitch"]["threshold"], json!(70.0));
        assert_eq!(std::fs::read(settings_path(&f.root)).unwrap(), before);
    }
}

#[test]
fn corrupt_local_degrades_reads_and_refuses_writes() {
    let f = fx();
    f.write_json(json!({"autoswitch": {"threshold": 80}}));
    std::fs::write(f.local(), "{not json").unwrap();
    assert_eq!(f.load().threshold, 80.0);
    assert!(config_err(f.set("autoswitch.cooldownSeconds", "600")).contains("not valid JSON"));
    assert_eq!(std::fs::read_to_string(f.local()).unwrap(), "{not json");
}

// --- helpers ---

#[test]
fn parse_model_names_trims_and_dedupes() {
    assert_eq!(parse_model_names(None), Vec::<String>::new());
    assert_eq!(parse_model_names(Some("")), Vec::<String>::new());
    assert_eq!(
        parse_model_names(Some(" Fable, opus ,fable,,Opus ")),
        ["Fable", "opus"]
    );
}

#[test]
fn format_setting_value_matches_python() {
    use SettingValue as V;
    assert_eq!(format_setting_value(&V::None), "(none)");
    assert_eq!(format_setting_value(&V::Bool(true)), "true");
    assert_eq!(format_setting_value(&V::Float(40.0)), "40");
    assert_eq!(format_setting_value(&V::Float(99.9)), "99.9");
    assert_eq!(format_setting_value(&V::Int(3)), "3");
    assert_eq!(format_setting_value(&V::Str("x".into())), "x");
}

#[test]
fn sequence_ratio_matches_difflib() {
    let r = |a: &str, b: &str| {
        sequence_ratio(
            &a.chars().collect::<Vec<_>>(),
            &b.chars().collect::<Vec<_>>(),
        )
    };
    // Values from Python's difflib.SequenceMatcher(None, a, b).ratio().
    assert_eq!(r("abcd", "bcde"), 0.75);
    assert_eq!(r("threshold", "treshold"), 2.0 * 8.0 / 17.0);
    assert_eq!(r("", ""), 1.0);
    assert_eq!(r("abc", "xyz"), 0.0);
}

#[test]
fn settings_stamp_tracks_both_files() {
    let f = fx();
    assert_eq!(settings_stamp(&f.root), (None, None));
    f.write("{}");
    std::fs::write(f.local(), "{}").unwrap();
    let (a, b) = settings_stamp(&f.root);
    assert!(a.is_some() && b.is_some());
}
