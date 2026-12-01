//! `cswap tui`, `cswap watch` and `cswap menubar`: open the tray app.
//!
//! The Python version's Textual dashboard and macOS menu bar are replaced by
//! one Tauri app (`apps/tray`, see `docs/use/tray.md`). These verbs start it with
//! the launch argument for the view asked for; the app is single-instance, so
//! a running one brings that view forward instead.

use std::io;
use std::path::Path;
use std::process::{Command as Process, Stdio};

use crate::parse::MenubarAction;

/// The tray app's executable name (`mainBinaryName` in `tauri.conf.json`).
pub const TRAY_BINARY: &str = "cswap-tray";
/// Where building and installing the tray app is explained.
pub const TRAY_INSTALL_DOCS: &str =
    "https://github.com/tyevco/claude-swap-rs/tree/main/docs/install";
/// Its bundle identifier, for `open -b` on macOS.
pub const TRAY_BUNDLE_ID: &str = "io.github.tyevco.cswap";

/// Starts the app with one launch argument. The binaries use [`launch_tray`].
pub type AppLauncher = fn(exe: Option<&Path>, arg: &str) -> io::Result<()>;

/// The launch argument for a verb, or the message for the old menu bar
/// service flags, which `cswap service` (the auto-switch daemon) and the
/// app's **Start at login** setting replace.
pub fn launch_arg(verb: &str, action: Option<MenubarAction>) -> Result<&'static str, String> {
    match (verb, action) {
        ("watch", _) => Ok("--watch"),
        ("menubar", Some(MenubarAction::InstallService | MenubarAction::UninstallService)) => Err(
            "The menu bar service is gone. To run auto-switch in the background at login, \
             use `cswap service install` (or `cswap service uninstall`). To start the tray \
             app at login, open it with `cswap menubar` and turn on Settings ▸ Start at login."
                .into(),
        ),
        ("menubar", Some(MenubarAction::ServiceStatus)) => Err(
            "The auto-switch background service: `cswap service status`. The tray app's own \
             login item: Settings ▸ Start at login in the app."
                .into(),
        ),
        ("menubar", _) => Ok("--tray"),
        _ => Ok("--dashboard"),
    }
}

/// A launcher that never starts anything: the default outside the binaries.
pub fn no_launch(_exe: Option<&Path>, _arg: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "app launches are disabled in this context",
    ))
}

/// Start the tray app detached: a `cswap-tray` beside this executable first,
/// then (macOS) the installed bundle by identifier.
pub fn launch_tray(exe: Option<&Path>, arg: &str) -> io::Result<()> {
    if let Some(dir) = exe.and_then(Path::parent) {
        let beside = dir.join(format!("{TRAY_BINARY}{}", std::env::consts::EXE_SUFFIX));
        if beside.is_file() {
            return spawn_detached(Process::new(beside).arg(arg));
        }
    }
    if cfg!(target_os = "macos") {
        let status = Process::new("/usr/bin/open")
            .args(["-b", TRAY_BUNDLE_ID, "--args", arg])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() {
            return Ok(());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "the cswap tray app is not installed",
    ))
}

fn spawn_detached(cmd: &mut Process) -> io::Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbs_map_to_launch_arguments() {
        assert_eq!(launch_arg("tui", None), Ok("--dashboard"));
        assert_eq!(launch_arg("watch", None), Ok("--watch"));
        assert_eq!(
            launch_arg("menubar", Some(MenubarAction::Start)),
            Ok("--tray")
        );
        assert_eq!(
            launch_arg("menubar", Some(MenubarAction::Foreground)),
            Ok("--tray")
        );
        assert!(launch_arg("menubar", Some(MenubarAction::InstallService)).is_err());
        assert!(launch_arg("menubar", Some(MenubarAction::ServiceStatus)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_tray_binary_beside_the_cli_is_started() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("ran");
        let tray = tmp.path().join(TRAY_BINARY);
        std::fs::write(
            &tray,
            format!("#!/bin/sh\necho \"$1\" > '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&tray, std::fs::Permissions::from_mode(0o755)).unwrap();
        launch_tray(Some(&tmp.path().join("cswap")), "--watch").unwrap();
        // The script runs detached; give it up to 10 s on a loaded machine.
        for _ in 0..1000 {
            if marker.exists()
                && !std::fs::read_to_string(&marker)
                    .unwrap_or_default()
                    .is_empty()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "--watch");
    }
}
