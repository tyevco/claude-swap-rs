//! The app updating itself from GitHub releases: when to check, what the
//! dashboard and menus show, and what happens to the background service. The
//! download, its signature check and the install are `tauri-plugin-updater`'s;
//! `app.rs` drives it with these decisions.
//!
//! **Checks.** On launch and every [`CHECK_EVERY_SECS`] while
//! `check_for_updates` is on (a failed check is retried after
//! [`RETRY_AFTER_SECS`]), plus whenever the user asks. The plugin reads
//! `latest.json` from the latest GitHub release (the endpoint in
//! `tauri.conf.json`); a pre-release is never "latest", so a final release is
//! never moved onto one. Background failures are logged, not shown.
//!
//! **What installs.** The plugin replaces the `.app` on macOS, runs the NSIS
//! or MSI installer on Windows, and replaces the AppImage on Linux. A `.deb`
//! or `.rpm` install is the package manager's to replace, and a development
//! build has no bundle, so those are told where the release is instead
//! ([`install_support`]).
//!
//! **The background service.** When the service runs the `cswap` bundled with
//! this app, it is restarted onto the new build once the updated app starts
//! ([`after_launch`]). On Windows the installer cannot overwrite a running
//! `cswap.exe`, so the service is stopped before installing and started again
//! afterwards; a marker file ([`MARKER_FILENAME`]) carries that across the
//! relaunch. A service that runs another `cswap` (one in `~/.local/bin`, say)
//! is left alone and the dashboard says so.

use std::path::{Path, PathBuf};

use cswap_core::service::ServiceStatus;
use cswap_core::{Env, Platform};
use serde::Serialize;
use serde_json::{Map, Value};

/// Seconds between automatic checks.
pub const CHECK_EVERY_SECS: f64 = 6.0 * 3600.0;
/// Seconds before a failed automatic check is tried again.
pub const RETRY_AFTER_SECS: f64 = 30.0 * 60.0;
/// The release page, for installs the updater cannot replace.
pub const RELEASES_PAGE: &str = "https://github.com/tyevco/claude-swap-rs/releases/latest";
/// Left in the backup root while an update installs: the service is to be
/// started (or restarted) once the new build runs.
pub const MARKER_FILENAME: &str = "tray_update.json";

/// Where an update stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    /// No check has finished yet.
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available,
    /// Downloading, verifying and installing; the app relaunches after.
    Installing,
    /// The last check failed and nothing is known to be available.
    Failed,
}

/// What the dashboard shows (the `update` event and `update_status`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateView {
    pub phase: Phase,
    /// This build's version.
    pub current: String,
    /// The newer version on offer.
    pub version: Option<String>,
    pub notes: Option<String>,
    /// Whether this copy can install it in place.
    pub installable: bool,
    /// Why it cannot, and what to do instead.
    pub manual: Option<String>,
    /// What the update does to the background service, when one is installed.
    pub service_note: Option<String>,
    /// The last failure, in words.
    pub error: Option<String>,
    /// When the last check finished (epoch seconds).
    pub checked_at: Option<f64>,
    /// Download progress, 0 to 1, when the size is known.
    pub progress: Option<f64>,
    /// Automatic checks are on.
    pub auto: bool,
    pub releases_page: &'static str,
}

/// The update state the app keeps; every transition is a method so the rules
/// stay testable without the plugin.
#[derive(Debug, Clone, Default)]
pub struct Updates {
    view: UpdateView,
    last_attempt: Option<f64>,
    last_failed: bool,
    /// The version last announced with a notification.
    notified: Option<String>,
}

impl Updates {
    pub fn new(current: &str, support: Result<(), String>) -> Updates {
        let mut u = Updates::default();
        u.view.current = current.to_owned();
        u.view.releases_page = RELEASES_PAGE;
        u.set_support(support);
        u
    }

    pub fn set_support(&mut self, support: Result<(), String>) {
        self.view.installable = support.is_ok();
        self.view.manual = support.err();
    }

    pub fn set_service_note(&mut self, note: Option<String>) {
        self.view.service_note = note;
    }

    pub fn view(&self, auto: bool) -> UpdateView {
        UpdateView {
            auto,
            ..self.view.clone()
        }
    }

    /// The version to offer in the menus, while one is available.
    pub fn offered(&self) -> Option<&str> {
        match self.view.phase {
            Phase::Available | Phase::Installing => self.view.version.as_deref(),
            _ => None,
        }
    }

    /// [`Updates::offered`] with whether this copy installs it, for the menus.
    pub fn menu_offer(&self) -> Option<(String, bool)> {
        self.offered()
            .map(|v| (v.to_owned(), self.view.installable))
    }

    pub fn installing(&self) -> bool {
        self.view.phase == Phase::Installing
    }

    /// Whether an automatic check is due at `now`.
    pub fn due(&self, now: f64) -> bool {
        if matches!(self.view.phase, Phase::Checking | Phase::Installing) {
            return false;
        }
        match self.last_attempt {
            None => true,
            Some(at) => {
                let wait = if self.last_failed {
                    RETRY_AFTER_SECS
                } else {
                    CHECK_EVERY_SECS
                };
                now - at >= wait
            }
        }
    }

    /// Start a check; `false` when one is running or an install is under way.
    pub fn begin_check(&mut self, now: f64) -> bool {
        if matches!(self.view.phase, Phase::Checking | Phase::Installing) {
            return false;
        }
        self.last_attempt = Some(now);
        self.view.phase = Phase::Checking;
        true
    }

    /// A check finished: `Some((version, notes))` when a newer release exists.
    pub fn checked(&mut self, now: f64, found: Option<(String, Option<String>)>) {
        self.last_failed = false;
        self.view.checked_at = Some(now);
        self.view.error = None;
        self.view.progress = None;
        match found {
            Some((version, notes)) => {
                self.view.phase = Phase::Available;
                self.view.version = Some(version);
                self.view.notes = notes;
            }
            None => {
                self.view.phase = Phase::UpToDate;
                self.view.version = None;
                self.view.notes = None;
            }
        }
    }

    /// A check failed. An update found earlier stays on offer.
    pub fn check_failed(&mut self, now: f64, error: String) {
        self.last_failed = true;
        self.view.checked_at = Some(now);
        self.view.error = Some(error);
        self.view.phase = if self.view.version.is_some() {
            Phase::Available
        } else {
            Phase::Failed
        };
    }

    /// Start installing; `false` unless an update is on offer and this copy
    /// can install it.
    pub fn begin_install(&mut self) -> bool {
        if self.view.phase != Phase::Available || !self.view.installable {
            return false;
        }
        self.view.phase = Phase::Installing;
        self.view.error = None;
        self.view.progress = None;
        true
    }

    /// Bytes downloaded so far of `total`.
    pub fn progress(&mut self, done: u64, total: Option<u64>) {
        self.view.progress = total
            .filter(|t| *t > 0)
            .map(|t| (done as f64 / t as f64).min(1.0));
    }

    /// The install failed; the update stays on offer to try again.
    pub fn install_failed(&mut self, error: String) {
        self.view.phase = Phase::Available;
        self.view.error = Some(error);
        self.view.progress = None;
    }

    /// The version to announce with a notification, once per version.
    pub fn announce(&mut self) -> Option<String> {
        let version = self.offered()?.to_owned();
        if self.notified.as_deref() == Some(version.as_str()) {
            return None;
        }
        self.notified = Some(version.clone());
        Some(version)
    }
}

/// Whether this copy of the app can update itself in place. `debug`: a
/// development build; `appimage`: running from an AppImage (`APPIMAGE` set).
pub fn install_support(platform: Platform, debug: bool, appimage: bool) -> Result<(), String> {
    if debug {
        return Err(
            "This is a development build; updates install only into a released app.".into(),
        );
    }
    if matches!(platform, Platform::Linux | Platform::Wsl) && !appimage {
        return Err(
            "This copy came from a .deb or .rpm package, which the app cannot replace. Install \
             the newer package from the release page, or update it through your package manager."
                .into(),
        );
    }
    Ok(())
}

/// The `cswap` bundled beside the app's executable in `exe_dir`, when there.
pub fn bundled_cli(exe_dir: Option<&Path>, platform: Platform) -> Option<PathBuf> {
    let name = if platform == Platform::Windows {
        "cswap.exe"
    } else {
        "cswap"
    };
    exe_dir.map(|d| d.join(name)).filter(|p| p.is_file())
}

/// The background service, as an update sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServicePlan {
    NotInstalled,
    /// It runs the `cswap` bundled with this app.
    Bundled {
        running: bool,
    },
    /// It runs another `cswap`, left as it is.
    Elsewhere(PathBuf),
}

pub fn service_plan(status: Option<&ServiceStatus>, bundled: Option<&Path>) -> ServicePlan {
    let Some(status) = status.filter(|s| s.installed) else {
        return ServicePlan::NotInstalled;
    };
    let exe = status.exe.clone().unwrap_or_default();
    match bundled {
        Some(b) if same_file(&exe, b) => ServicePlan::Bundled {
            running: status.running,
        },
        _ => ServicePlan::Elsewhere(exe),
    }
}

/// What the dashboard says about the service and an update.
pub fn service_note(plan: &ServicePlan) -> Option<String> {
    match plan {
        ServicePlan::NotInstalled => None,
        ServicePlan::Bundled { .. } => Some(
            "The background service runs this app's cswap; it restarts on the new version after \
             the update."
                .into(),
        ),
        ServicePlan::Elsewhere(exe) => Some(format!(
            "The background service runs {}, not this app's cswap, so the update leaves it as it \
             is. Update that copy with `cswap upgrade`.",
            exe.display()
        )),
    }
}

/// What to do with the service once the app starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceFix {
    Restart,
    Start,
}

/// The service step after launch. `marker`: an update was installed while
/// the bundled service ran ([`write_marker`]); `service_version`: the running
/// service's version, from its stamp. A running bundled service on another
/// version than `app_version` is restarted even without a marker, so an
/// update installed by hand is picked up too.
pub fn after_launch(
    plan: &ServicePlan,
    marker: bool,
    service_version: Option<&str>,
    app_version: &str,
) -> Option<ServiceFix> {
    let ServicePlan::Bundled { running } = plan else {
        return None;
    };
    match (running, marker) {
        (true, true) => Some(ServiceFix::Restart),
        (false, true) => Some(ServiceFix::Start),
        (true, false) => service_version
            .filter(|v| *v != app_version)
            .map(|_| ServiceFix::Restart),
        (false, false) => None,
    }
}

pub fn marker_path(backup_dir: &Path) -> PathBuf {
    backup_dir.join(MARKER_FILENAME)
}

/// Record that the bundled service is to run again after the update.
pub fn write_marker(env: &Env, backup_dir: &Path) -> cswap_core::Result<()> {
    let mut map = Map::new();
    map.insert("restart_service".into(), Value::Bool(true));
    cswap_core::settings::atomic_write_json(env, &marker_path(backup_dir), &map)
}

/// Whether the marker was there; it is removed either way.
pub fn take_marker(env: &Env, backup_dir: &Path) -> bool {
    let path = marker_path(backup_dir);
    if !path.exists() {
        return false;
    }
    if env.check_write(&path).is_ok()
        && let Err(e) = std::fs::remove_file(&path)
    {
        log::warn!(target: "cswap::tray", "could not remove {}: {e}", path.display());
    }
    true
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cswap_core::service::Manager;

    const NOW: f64 = 1_800_000_000.0;

    fn found(v: &str) -> Option<(String, Option<String>)> {
        Some((v.into(), Some("notes".into())))
    }

    #[test]
    fn checks_on_launch_then_every_six_hours_and_retries_sooner_after_a_failure() {
        let mut u = Updates::new("0.1.1", Ok(()));
        assert!(u.due(NOW));
        assert!(u.begin_check(NOW));
        assert!(!u.due(NOW + CHECK_EVERY_SECS), "not while checking");
        assert!(!u.begin_check(NOW), "one check at a time");
        u.checked(NOW, None);
        assert_eq!(u.view(true).phase, Phase::UpToDate);
        assert!(!u.due(NOW + CHECK_EVERY_SECS - 1.0));
        assert!(u.due(NOW + CHECK_EVERY_SECS));

        u.begin_check(NOW + CHECK_EVERY_SECS);
        u.check_failed(NOW + CHECK_EVERY_SECS, "offline".into());
        let v = u.view(true);
        assert_eq!(v.phase, Phase::Failed);
        assert_eq!(v.error.as_deref(), Some("offline"));
        assert!(!u.due(NOW + CHECK_EVERY_SECS + RETRY_AFTER_SECS - 1.0));
        assert!(u.due(NOW + CHECK_EVERY_SECS + RETRY_AFTER_SECS));
    }

    #[test]
    fn a_found_update_stays_on_offer_through_a_failed_check() {
        let mut u = Updates::new("0.1.1", Ok(()));
        u.begin_check(NOW);
        u.checked(NOW, found("0.1.2"));
        assert_eq!(u.offered(), Some("0.1.2"));
        u.begin_check(NOW + 1.0);
        assert_eq!(u.offered(), None, "not while checking");
        u.check_failed(NOW + 1.0, "offline".into());
        assert_eq!(u.view(true).phase, Phase::Available);
        assert_eq!(u.offered(), Some("0.1.2"));
        // A later check that finds nothing withdraws it.
        u.begin_check(NOW + 2.0);
        u.checked(NOW + 2.0, None);
        assert_eq!(u.offered(), None);
        assert_eq!(u.view(true).version, None);
    }

    #[test]
    fn install_needs_an_offer_and_support_and_a_failure_offers_it_again() {
        let mut u = Updates::new("0.1.1", Ok(()));
        assert!(!u.begin_install(), "nothing on offer");
        u.begin_check(NOW);
        u.checked(NOW, found("0.1.2"));
        assert_eq!(u.menu_offer(), Some(("0.1.2".into(), true)));
        assert!(u.begin_install());
        assert!(u.installing());
        assert!(!u.begin_install(), "already installing");
        assert!(!u.begin_check(NOW), "no check during an install");
        u.progress(50, Some(200));
        assert_eq!(u.view(true).progress, Some(0.25));
        u.progress(50, None);
        assert_eq!(u.view(true).progress, None);
        u.install_failed("signature mismatch".into());
        let v = u.view(false);
        assert_eq!(v.phase, Phase::Available);
        assert_eq!(v.error.as_deref(), Some("signature mismatch"));
        assert!(!v.auto);

        let mut deb = Updates::new("0.1.1", Err("package".into()));
        deb.begin_check(NOW);
        deb.checked(NOW, found("0.1.2"));
        assert!(!deb.begin_install());
        let v = deb.view(true);
        assert!(!v.installable);
        assert_eq!(v.manual.as_deref(), Some("package"));
        assert_eq!(deb.offered(), Some("0.1.2"), "still announced");
    }

    #[test]
    fn each_version_is_announced_once() {
        let mut u = Updates::new("0.1.1", Ok(()));
        assert_eq!(u.announce(), None);
        u.begin_check(NOW);
        u.checked(NOW, found("0.1.2"));
        assert_eq!(u.announce().as_deref(), Some("0.1.2"));
        assert_eq!(u.announce(), None);
        u.begin_check(NOW + 1.0);
        u.checked(NOW + 1.0, found("0.1.3"));
        assert_eq!(u.announce().as_deref(), Some("0.1.3"));
    }

    #[test]
    fn deb_rpm_and_development_builds_do_not_install() {
        assert!(install_support(Platform::MacOs, false, false).is_ok());
        assert!(install_support(Platform::Windows, false, false).is_ok());
        assert!(install_support(Platform::Linux, false, true).is_ok());
        let deb = install_support(Platform::Linux, false, false).unwrap_err();
        assert!(deb.contains(".deb or .rpm"), "{deb}");
        let dev = install_support(Platform::MacOs, true, false).unwrap_err();
        assert!(dev.contains("development build"), "{dev}");
    }

    fn status(exe: &Path, installed: bool, running: bool) -> ServiceStatus {
        ServiceStatus {
            manager: Manager::Launchd,
            installed,
            running,
            state: None,
            pid: running.then_some(42),
            exe: Some(exe.to_path_buf()),
            exe_exists: exe.is_file(),
            current_exe: None,
            definition: None,
            log: PathBuf::from("service.log"),
            version: None,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn the_service_plan_follows_the_executable_it_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let app_dir = tmp.path().join("cswap.app/Contents/MacOS");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(app_dir.join("cswap"), b"bin").unwrap();
        let other = tmp.path().join("bin/cswap");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, b"bin").unwrap();

        let bundled = bundled_cli(Some(&app_dir), Platform::MacOs).unwrap();
        assert_eq!(bundled_cli(Some(tmp.path()), Platform::MacOs), None);
        assert_eq!(bundled_cli(None, Platform::MacOs), None);

        assert_eq!(
            service_plan(None, Some(&bundled)),
            ServicePlan::NotInstalled
        );
        let off = status(&bundled, false, false);
        assert_eq!(
            service_plan(Some(&off), Some(&bundled)),
            ServicePlan::NotInstalled
        );
        let ours = status(&bundled, true, true);
        let plan = service_plan(Some(&ours), Some(&bundled));
        assert_eq!(plan, ServicePlan::Bundled { running: true });
        assert!(service_note(&plan).unwrap().contains("restarts"));
        let theirs = status(&other, true, true);
        let plan = service_plan(Some(&theirs), Some(&bundled));
        assert_eq!(plan, ServicePlan::Elsewhere(other.clone()));
        let note = service_note(&plan).unwrap();
        assert!(note.contains(&other.display().to_string()), "{note}");
        assert!(note.contains("leaves it"), "{note}");
        // No bundled copy (a development build): never ours.
        assert!(matches!(
            service_plan(Some(&ours), None),
            ServicePlan::Elsewhere(_)
        ));
        assert_eq!(service_note(&ServicePlan::NotInstalled), None);
    }

    #[test]
    fn after_launch_restarts_a_stale_or_marked_bundled_service() {
        let running = ServicePlan::Bundled { running: true };
        let stopped = ServicePlan::Bundled { running: false };
        let v = "0.1.2";
        assert_eq!(
            after_launch(&running, true, Some(v), v),
            Some(ServiceFix::Restart)
        );
        assert_eq!(
            after_launch(&stopped, true, None, v),
            Some(ServiceFix::Start)
        );
        assert_eq!(
            after_launch(&running, false, Some("0.1.1"), v),
            Some(ServiceFix::Restart)
        );
        assert_eq!(after_launch(&running, false, Some(v), v), None);
        assert_eq!(after_launch(&running, false, None, v), None);
        assert_eq!(after_launch(&stopped, false, None, v), None);
        let elsewhere = ServicePlan::Elsewhere(PathBuf::from("/x/cswap"));
        assert_eq!(after_launch(&elsewhere, true, Some("0.1.1"), v), None);
        assert_eq!(
            after_launch(&ServicePlan::NotInstalled, true, None, v),
            None
        );
    }

    #[test]
    fn the_updater_config_parses_and_points_at_the_latest_release() {
        let conf: Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("tauri.conf.json");
        let updater: tauri_plugin_updater::Config =
            serde_json::from_value(conf["plugins"]["updater"].clone()).expect("updater config");
        assert_eq!(
            updater
                .endpoints
                .iter()
                .map(|u| u.as_str())
                .collect::<Vec<_>>(),
            [format!("{RELEASES_PAGE}/download/latest.json")]
        );
        assert!(!updater.dangerous_insecure_transport_protocol);
        // The key Tauri writes is base64 of a minisign public key file.
        use base64::Engine as _;
        let key = base64::engine::general_purpose::STANDARD
            .decode(updater.pubkey.trim())
            .expect("base64 public key");
        assert!(String::from_utf8_lossy(&key).contains("minisign public key"));

        let release: Value = serde_json::from_str(include_str!("../tauri.release.conf.json"))
            .expect("tauri.release.conf.json");
        assert_eq!(
            release["bundle"]["createUpdaterArtifacts"],
            Value::Bool(true)
        );
    }

    #[test]
    fn the_marker_is_taken_once() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let backup = env.home.join(".claude-swap-backup");
        std::fs::create_dir_all(&backup).unwrap();
        assert!(!take_marker(&env, &backup));
        write_marker(&env, &backup).unwrap();
        assert!(marker_path(&backup).exists());
        assert!(take_marker(&env, &backup));
        assert!(!marker_path(&backup).exists());
        assert!(!take_marker(&env, &backup));
    }
}
