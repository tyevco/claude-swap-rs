//! `cswap tui`, `cswap watch` and `cswap menubar`: open the tray app.
//!
//! The Python version's Textual dashboard and macOS menu bar are replaced by
//! one Tauri app (`apps/tray`, see `docs/use/tray.md`). These verbs start it with
//! the launch argument for the view asked for; the app is single-instance, so
//! a running one brings that view forward instead.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use cswap_core::{Env, Platform};

use crate::parse::MenubarAction;

/// The tray app's executable name (`mainBinaryName` in `tauri.conf.json`).
pub const TRAY_BINARY: &str = "cswap-tray";
/// Where the tray app's installers are published.
pub const TRAY_DOWNLOAD: &str = "https://github.com/tyevco/claude-swap-rs/releases/latest";
/// Where installing the tray app (and building it from source) is explained.
pub const TRAY_INSTALL_DOCS: &str =
    "https://github.com/tyevco/claude-swap-rs/tree/main/docs/install";
/// The folder the Windows installers create, named after `productName` in
/// `tauri.conf.json`: `%LOCALAPPDATA%\cswap` for the per-user NSIS installer
/// (`$LOCALAPPDATA\${PRODUCTNAME}` in the NSIS template of Tauri CLI 2.13),
/// `%ProgramFiles%\cswap` for the MSI and a per-machine NSIS install.
pub const WINDOWS_INSTALL_DIR: &str = "cswap";
/// Its bundle identifier, for `open -b` on macOS.
pub const TRAY_BUNDLE_ID: &str = "io.github.tyevco.cswap";

/// Starts the app with one launch argument. The binaries use [`launch_tray`].
pub type AppLauncher = fn(env: &Env, exe: Option<&Path>, arg: &str) -> io::Result<()>;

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
pub fn no_launch(_env: &Env, _exe: Option<&Path>, _arg: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "app launches are disabled in this context",
    ))
}

/// Where an installed `cswap-tray` executable is looked for, in order:
///
/// 1. beside this executable (the installers put `cswap` beside the app, and
///    a source build can copy one next to the other);
/// 2. on Windows, the installers' folders under `%LOCALAPPDATA%` and
///    `%ProgramFiles%` ([`WINDOWS_INSTALL_DIR`]);
/// 3. outside macOS, each directory on `PATH` (the Windows installer adds its
///    folder to the user's `PATH`);
/// 4. on Linux, `/usr/bin`, where the `.deb` and `.rpm` install it.
///
/// macOS is left to `open -b` ([`launch_tray`]), which finds the bundle
/// wherever it was put.
pub fn tray_candidates(env: &Env, exe: Option<&Path>) -> Vec<PathBuf> {
    let windows = env.platform == Platform::Windows;
    let name = if windows {
        format!("{TRAY_BINARY}.exe")
    } else {
        TRAY_BINARY.to_string()
    };
    let mut out: Vec<PathBuf> = Vec::new();
    out.extend(exe.and_then(Path::parent).map(|dir| dir.join(&name)));
    if windows {
        for var in ["LOCALAPPDATA", "ProgramFiles"] {
            if let Some(base) = env.var_nonempty(var) {
                out.push(Path::new(base).join(WINDOWS_INSTALL_DIR).join(&name));
            }
        }
    }
    if env.platform != Platform::MacOs {
        let path = env
            .var_nonempty("PATH")
            .or_else(|| env.var_nonempty("Path"));
        if let Some(path) = path {
            out.extend(
                std::env::split_paths(path)
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join(&name)),
            );
        }
    }
    if matches!(env.platform, Platform::Linux | Platform::Wsl) {
        out.push(Path::new("/usr/bin").join(&name));
    }
    out
}

/// The first of [`tray_candidates`] that exists.
pub fn find_tray(env: &Env, exe: Option<&Path>) -> Option<PathBuf> {
    tray_candidates(env, exe).into_iter().find(|p| p.is_file())
}

/// Start the tray app detached: the first [`find_tray`] hit, else (macOS)
/// the installed bundle by identifier.
pub fn launch_tray(env: &Env, exe: Option<&Path>, arg: &str) -> io::Result<()> {
    if let Some(tray) = find_tray(env, exe) {
        return spawn_detached(Process::new(tray).arg(arg));
    }
    if env.platform == Platform::MacOs {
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
        let env = cswap_core::Env::sandbox(tmp.path(), Platform::Linux);
        launch_tray(&env, Some(&tmp.path().join("cswap")), "--watch").unwrap();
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

    /// An empty file standing in for an installed executable.
    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
    }

    #[test]
    fn a_tray_beside_the_cli_comes_first() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let on_path = tmp.path().join("elsewhere");
        touch(&bin.join(TRAY_BINARY));
        touch(&on_path.join(TRAY_BINARY));
        let env = Env::sandbox(tmp.path(), Platform::Linux).with_var("PATH", on_path.as_os_str());
        assert_eq!(
            find_tray(&env, Some(&bin.join("cswap"))),
            Some(bin.join(TRAY_BINARY))
        );
    }

    #[test]
    fn linux_finds_the_tray_on_path_and_in_usr_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        let apps = tmp.path().join("apps");
        touch(&apps.join(TRAY_BINARY));
        let path = std::env::join_paths([&empty, &apps]).unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux).with_var("PATH", path);
        let cli = tmp.path().join("cli").join("cswap");
        assert_eq!(find_tray(&env, Some(&cli)), Some(apps.join(TRAY_BINARY)));
        let candidates = tray_candidates(&env, Some(&cli));
        assert_eq!(
            candidates.last(),
            Some(&PathBuf::from("/usr/bin").join(TRAY_BINARY))
        );
    }

    #[test]
    fn relative_path_entries_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux).with_var("PATH", "relative");
        assert!(
            tray_candidates(&env, None)
                .iter()
                .all(|p| !p.starts_with("relative"))
        );
    }

    #[test]
    fn windows_finds_the_per_user_install_before_program_files() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("Local");
        let program_files = tmp.path().join("Program Files");
        let exe = format!("{TRAY_BINARY}.exe");
        touch(&program_files.join(WINDOWS_INSTALL_DIR).join(&exe));
        let env = Env::sandbox(tmp.path(), Platform::Windows)
            .with_var("LOCALAPPDATA", local.as_os_str())
            .with_var("ProgramFiles", program_files.as_os_str())
            .without_var("PATH");
        let cli = tmp.path().join("cli").join("cswap.exe");
        assert_eq!(
            find_tray(&env, Some(&cli)),
            Some(program_files.join(WINDOWS_INSTALL_DIR).join(&exe))
        );
        touch(&local.join(WINDOWS_INSTALL_DIR).join(&exe));
        assert_eq!(
            find_tray(&env, Some(&cli)),
            Some(local.join(WINDOWS_INSTALL_DIR).join(&exe))
        );
    }

    #[test]
    fn macos_leaves_the_lookup_to_open() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("apps");
        touch(&apps.join(TRAY_BINARY));
        let env = Env::sandbox(tmp.path(), Platform::MacOs).with_var("PATH", apps.as_os_str());
        assert_eq!(tray_candidates(&env, None), Vec::<PathBuf>::new());
    }
}
