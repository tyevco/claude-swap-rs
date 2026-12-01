//! Launch arguments and the terminal hand-off for `cswap login`.
//!
//! ## Launch arguments
//!
//! The app understands one view argument, so `cswap tui`, `cswap watch` and
//! `cswap menubar` can open it on the right screen:
//!
//! | Argument | Opens |
//! |---|---|
//! | (none), `--tray`, `--autostart` | the tray only |
//! | `--dashboard` | the dashboard window |
//! | `--watch` | the dashboard's Watch view |
//! | `--auto` | the dashboard's Auto view |
//! | `--switch` | the dashboard's Switch view |
//!
//! The app is single-instance: a second launch forwards its arguments to the
//! running one and exits, so `cswap watch` with the tray already running
//! brings the window forward instead of starting a second tray.
//!
//! ## Signing in
//!
//! Claude Code's sign-in is a terminal prompt and the tray has no terminal,
//! so "Sign in to another account…" runs `cswap login` in the user's
//! terminal: on macOS through a `login.command` file under the backup root
//! (macOS opens one in the default terminal app), as the Python menu bar
//! does; on Windows in a new console window; on Linux in the first terminal
//! emulator found.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use cswap_core::Platform;

/// The dashboard view a launch asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Overview,
    Switch,
    Watch,
    Auto,
}

impl View {
    pub fn as_str(self) -> &'static str {
        match self {
            View::Overview => "overview",
            View::Switch => "switch",
            View::Watch => "watch",
            View::Auto => "auto",
        }
    }
}

/// The view the arguments ask for; `None` for the tray only. The last view
/// argument wins; unknown arguments are ignored (the OS adds its own, such as
/// macOS's `-psn_…`).
pub fn requested_view<S: AsRef<str>>(args: &[S]) -> Option<View> {
    let mut view = None;
    for arg in args {
        match arg.as_ref() {
            "--dashboard" => view = Some(View::Overview),
            "--switch" => view = Some(View::Switch),
            "--watch" => view = Some(View::Watch),
            "--auto" => view = Some(View::Auto),
            "--tray" | "--autostart" => view = None,
            _ => {}
        }
    }
    view
}

pub const LOGIN_COMMAND_NAME: &str = "login.command";

/// The `cswap` to run: the binary beside this app's executable, else the first
/// on `PATH`, else in the usual install directories, else the bare name for
/// the terminal's login shell to resolve.
pub fn resolve_program(
    exe_dir: Option<&Path>,
    path_var: Option<&OsStr>,
    home: &Path,
    platform: Platform,
) -> String {
    let name = if platform == Platform::Windows {
        "cswap.exe"
    } else {
        "cswap"
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    dirs.extend(exe_dir.map(Path::to_path_buf));
    if let Some(p) = path_var {
        dirs.extend(std::env::split_paths(p));
    }
    dirs.push(home.join(".cargo").join("bin"));
    dirs.push(home.join(".local").join("bin"));
    if platform != Platform::Windows {
        dirs.push("/opt/homebrew/bin".into());
        dirs.push("/usr/local/bin".into());
    }
    dirs.iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cswap".into())
}

/// `shlex.quote`: a word the shell reads back unchanged.
pub fn shell_quote(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c));
    if safe {
        word.into()
    } else {
        format!("'{}'", word.replace('\'', r#"'"'"'"#))
    }
}

/// The `login.command` script: the command line and nothing else.
pub fn login_script(program: &str) -> String {
    format!("#!/bin/sh\nexec {} login\n", shell_quote(program))
}

/// The commands to try, in order, to open a terminal running
/// `<program> login`. `script` is the `login.command` file (macOS).
pub fn terminal_commands(
    platform: Platform,
    program: &str,
    script: &Path,
) -> Vec<(String, Vec<String>)> {
    let s = |v: &str| v.to_owned();
    match platform {
        Platform::MacOs => vec![(s("open"), vec![script.to_string_lossy().into_owned()])],
        Platform::Windows => vec![(
            s("cmd"),
            vec![
                s("/c"),
                s("start"),
                s("cswap login"),
                s("cmd"),
                s("/k"),
                program.into(),
                s("login"),
            ],
        )],
        _ => {
            let line = format!("{} login", shell_quote(program));
            let mut out = Vec::new();
            for term in [
                "x-terminal-emulator",
                "gnome-terminal",
                "konsole",
                "xfce4-terminal",
            ] {
                let flag = if term == "gnome-terminal" { "--" } else { "-e" };
                let args = if flag == "--" {
                    vec![s("--"), s("sh"), s("-c"), line.clone()]
                } else {
                    vec![s("-e"), s("sh"), s("-c"), line.clone()]
                };
                out.push((s(term), args));
            }
            out.push((s("xterm"), vec![s("-e"), s("sh"), s("-c"), line]));
            out
        }
    }
}

/// The command that reveals `target` in the platform's file manager.
pub fn reveal_command(platform: Platform, target: &Path, is_file: bool) -> (String, Vec<String>) {
    let t = target.to_string_lossy().into_owned();
    match platform {
        Platform::MacOs if is_file => ("open".into(), vec!["-R".into(), t]),
        Platform::MacOs => ("open".into(), vec![t]),
        Platform::Windows if is_file => ("explorer".into(), vec![format!("/select,{t}")]),
        Platform::Windows => ("explorer".into(), vec![t]),
        _ => {
            let dir = if is_file {
                target
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or(t)
            } else {
                t
            };
            ("xdg-open".into(), vec![dir])
        }
    }
}

/// The command that opens `url` in the default browser.
pub fn open_url_command(platform: Platform, url: &str) -> (String, Vec<String>) {
    match platform {
        Platform::MacOs => ("open".into(), vec![url.into()]),
        // `start` would need cmd and its quoting; this opens the URL handler
        // directly, without a console.
        Platform::Windows => (
            "rundll32".into(),
            vec!["url.dll,FileProtocolHandler".into(), url.into()],
        ),
        _ => ("xdg-open".into(), vec![url.into()]),
    }
}

/// A dashboard view's name as the frontend knows it, for a name from a menu
/// action; `None` for an unknown one.
pub fn view_name(name: &str) -> Option<&'static str> {
    ["overview", "switch", "watch", "auto", "settings"]
        .into_iter()
        .find(|v| *v == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_view_names() {
        assert_eq!(
            open_url_command(Platform::Linux, "https://x"),
            ("xdg-open".into(), vec!["https://x".to_string()])
        );
        assert_eq!(open_url_command(Platform::Windows, "u").0, "rundll32");
        assert_eq!(view_name("settings"), Some("settings"));
        assert_eq!(view_name("nope"), None);
    }

    #[test]
    fn view_arguments() {
        assert_eq!(requested_view::<&str>(&[]), None);
        assert_eq!(requested_view(&["--autostart"]), None);
        assert_eq!(requested_view(&["--dashboard"]), Some(View::Overview));
        assert_eq!(requested_view(&["-psn_0_1", "--watch"]), Some(View::Watch));
        assert_eq!(requested_view(&["--watch", "--auto"]), Some(View::Auto));
        assert_eq!(requested_view(&["--switch", "--tray"]), None);
        assert_eq!(View::Watch.as_str(), "watch");
    }

    #[test]
    fn quoting_matches_shlex() {
        assert_eq!(shell_quote("/usr/local/bin/cswap"), "/usr/local/bin/cswap");
        assert_eq!(shell_quote("/Users/a b/cswap"), "'/Users/a b/cswap'");
        assert_eq!(shell_quote("it's"), r#"'it'"'"'s'"#);
        assert_eq!(shell_quote(""), "''");
        assert_eq!(
            login_script("/Users/a b/cswap"),
            "#!/bin/sh\nexec '/Users/a b/cswap' login\n"
        );
    }

    #[test]
    fn resolves_the_program_beside_the_app_then_on_path() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let home = tmp.path().join("home");
        let path = std::env::join_paths([&bin]).unwrap();
        assert_eq!(
            resolve_program(Some(&app), Some(&path), &home, Platform::Linux),
            "cswap"
        );
        std::fs::write(bin.join("cswap"), "").unwrap();
        assert_eq!(
            resolve_program(Some(&app), Some(&path), &home, Platform::Linux),
            bin.join("cswap").to_string_lossy()
        );
        std::fs::write(app.join("cswap"), "").unwrap();
        assert_eq!(
            resolve_program(Some(&app), Some(&path), &home, Platform::Linux),
            app.join("cswap").to_string_lossy()
        );
    }

    #[test]
    fn terminal_commands_per_platform() {
        let script = Path::new("/b/login.command");
        assert_eq!(
            terminal_commands(Platform::MacOs, "cswap", script),
            vec![("open".to_owned(), vec!["/b/login.command".to_owned()])]
        );
        let win = terminal_commands(Platform::Windows, "C:\\cswap.exe", script);
        assert_eq!(win[0].0, "cmd");
        assert_eq!(win[0].1[5..], ["C:\\cswap.exe", "login"]);
        let linux = terminal_commands(Platform::Linux, "/a b/cswap", script);
        assert_eq!(linux[0].0, "x-terminal-emulator");
        assert_eq!(linux[0].1.last().unwrap(), "'/a b/cswap' login");
        assert_eq!(linux.last().unwrap().0, "xterm");
    }

    #[test]
    fn reveal_per_platform() {
        let log = Path::new("/b/claude-swap.log");
        assert_eq!(
            reveal_command(Platform::MacOs, log, true),
            (
                "open".into(),
                vec!["-R".into(), "/b/claude-swap.log".into()]
            )
        );
        assert_eq!(
            reveal_command(Platform::Linux, log, true),
            ("xdg-open".into(), vec!["/b".into()])
        );
    }
}
