//! Console output styling. Ports `printer.py`.
//!
//! Subtle terminal styling with a single warm accent colour, dim secondary
//! text and bold for structure, falling back to plain text when colours are
//! off. Python keeps the colour decision and theme in process globals; here
//! they are a [`Printer`] value the caller builds once ([`Printer::detect`])
//! and passes to whatever prints. Colour detection reads the environment from
//! [`Env`] and takes whether stdout is a terminal as an argument, so core
//! never probes the real stdout.
//!
//! Python's `force_utf8_output` has no counterpart: Rust writes UTF-8 to the
//! standard streams regardless of the console's code page.

use std::io::Write;

use crate::{Env, Platform};

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";

struct Palette {
    accent: &'static str,
    muted: &'static str,
    red: &'static str,
    yellow: &'static str,
}

const DARK: Palette = Palette {
    // Warm salmon/terracotta (xterm 173).
    accent: "\x1b[38;5;173m",
    // Soft gray: readable, but quieter than normal text.
    muted: "\x1b[38;5;250m",
    red: "\x1b[31m",
    yellow: "\x1b[33m",
};

const LIGHT: Palette = Palette {
    // #954c2a burnt sienna.
    accent: "\x1b[38;2;149;76;42m",
    // #635d55.
    muted: "\x1b[38;2;99;93;85m",
    // #ad3128.
    red: "\x1b[38;2;173;49;40m",
    // #795911 deep ochre.
    yellow: "\x1b[38;2;121;89;17m",
};

/// The CLI colour palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

impl Theme {
    /// `set_theme`: `"light"` or `"dark"`; any other name falls back to dark.
    pub fn from_name(name: &str) -> Self {
        if name == "light" {
            Theme::Light
        } else {
            Theme::Dark
        }
    }

    fn palette(self) -> &'static Palette {
        match self {
            Theme::Dark => &DARK,
            Theme::Light => &LIGHT,
        }
    }
}

/// Whether the terminal takes ANSI colours.
///
/// `NO_COLOR` set (even empty) turns them off (<https://no-color.org/>);
/// `FORCE_COLOR` set turns them on; otherwise stdout must be a terminal. On
/// Windows that is enough once VT processing is enabled on the console; on
/// POSIX `TERM=dumb` turns them off.
pub fn detect_color_support(env: &Env, stdout_is_tty: bool) -> bool {
    if env.var("NO_COLOR").is_some() {
        return false;
    }
    if env.var("FORCE_COLOR").is_some() {
        return true;
    }
    if !stdout_is_tty {
        return false;
    }
    if env.platform == Platform::Windows {
        return enable_windows_vt();
    }
    env.var("TERM").is_none_or(|t| t != "dumb")
}

/// Turn on VT processing for the console behind stdout. Python treats a
/// failure here as "no colour" only when the call itself raises, which the
/// Win32 calls never do, so this always answers yes.
fn enable_windows_vt() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
            STD_OUTPUT_HANDLE, SetConsoleMode,
        };
        // SAFETY: plain Win32 calls on this process's own stdout handle; the
        // mode is written to a local before it is read.
        unsafe {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode: CONSOLE_MODE = 0;
            GetConsoleMode(handle, &mut mode);
            SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }
    true
}

/// Styles text and prints the error and warning lines.
///
/// [`Default`] is plain text in the dark palette: what a non-terminal gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Printer {
    pub color: bool,
    pub theme: Theme,
}

impl Printer {
    /// The colour decision for this process ([`detect_color_support`]), in
    /// the dark palette.
    pub fn detect(env: &Env, stdout_is_tty: bool) -> Self {
        Printer {
            color: detect_color_support(env, stdout_is_tty),
            theme: Theme::Dark,
        }
    }

    /// The same printer in the named palette (`set_theme`).
    pub fn with_theme(self, name: &str) -> Self {
        Printer {
            theme: Theme::from_name(name),
            ..self
        }
    }

    /// The same printer with colours on (`force_color`): for output captured
    /// into a buffer that a view re-renders with its ANSI codes intact.
    pub fn forced(self) -> Self {
        Printer {
            color: true,
            ..self
        }
    }

    fn style(&self, text: &str, codes: &[&str]) -> String {
        if !self.color {
            return text.to_owned();
        }
        format!("{}{text}{RESET}", codes.concat())
    }

    fn pal(&self) -> &'static Palette {
        self.theme.palette()
    }

    /// Warm accent colour for important elements.
    pub fn accent(&self, text: &str) -> String {
        self.style(text, &[self.pal().accent])
    }

    /// Slightly dimmer than normal: usage stats, org tags.
    pub fn muted(&self, text: &str) -> String {
        self.style(text, &[self.pal().muted])
    }

    /// Dim, for tertiary info: tree connectors, hints.
    pub fn dimmed(&self, text: &str) -> String {
        self.style(text, &[DIM])
    }

    /// Bold (no colour) for structure.
    pub fn bolded(&self, text: &str) -> String {
        self.style(text, &[BOLD])
    }

    /// Bold and accent, for key markers like `(active)`.
    pub fn bold_accent(&self, text: &str) -> String {
        self.style(text, &[BOLD, self.pal().accent])
    }

    /// Yellow, for warning-toned text ([`Printer::warning`] prints a line).
    pub fn yellowed(&self, text: &str) -> String {
        self.style(text, &[self.pal().yellow])
    }

    /// Red, as [`Printer::error`] prints it.
    pub fn reddened(&self, text: &str) -> String {
        self.style(text, &[self.pal().red])
    }

    /// Print an error line (red) to stderr.
    pub fn error(&self, msg: &str) {
        self.error_to(&mut std::io::stderr(), msg);
    }

    /// [`Printer::error`] into any writer.
    pub fn error_to(&self, out: &mut dyn Write, msg: &str) {
        let _ = writeln!(out, "{}", self.reddened(msg));
    }

    /// Print a warning line (yellow) to stdout.
    pub fn warning(&self, msg: &str) {
        self.warning_to(&mut std::io::stdout(), msg);
    }

    /// A warning on stderr: for anything a long-running process emits, since
    /// stderr stays line-buffered when redirected to a file and stdout does
    /// not, and for anything printed while stdout carries `--json` output.
    pub fn warning_stderr(&self, msg: &str) {
        self.warning_to(&mut std::io::stderr(), msg);
    }

    /// [`Printer::warning`] into any writer.
    pub fn warning_to(&self, out: &mut dyn Write, msg: &str) {
        let _ = writeln!(out, "{}", self.yellowed(msg));
    }
}

// ---------------------------------------------------------------------------
// Display helpers for process detection.

/// A human-readable label for a Claude Code entrypoint; an unknown one is
/// shown as is.
pub fn entrypoint_label(entrypoint: &str) -> &str {
    match entrypoint {
        "cli" => "CLI",
        "claude-vscode" => "VS Code",
        "claude-desktop" => "Desktop",
        "sdk-cli" | "sdk-ts" | "sdk-py" => "SDK",
        "mcp" => "MCP",
        "local-agent" => "Agent",
        "remote" => "Remote",
        other => other,
    }
}

/// A short display name for an IDE.
pub fn ide_short_name(ide_name: &str) -> &str {
    match ide_name {
        "Visual Studio Code" => "VS Code",
        other => other,
    }
}

/// Replace the home directory prefix with `~`. A plain text prefix test, as
/// Python's `str.startswith` is.
pub fn abbreviate_path(env: &Env, path: &str) -> String {
    let home = env.home.to_string_lossy();
    match path.strip_prefix(home.as_ref()) {
        Some(rest) => format!("~{rest}"),
        None => path.to_owned(),
    }
}

/// A millisecond epoch timestamp as an age: `just now`, `5m ago`, `2h ago`,
/// `2d ago`.
pub fn format_age(env: &Env, started_at_ms: i64) -> String {
    let now = crate::oauth::epoch_secs(env.clock.now()).floor() as i64;
    let elapsed = now - started_at_ms.div_euclid(1000);
    if elapsed < 60 {
        "just now".into()
    } else if elapsed < 3600 {
        format!("{}m ago", elapsed / 60)
    } else if elapsed < 86400 {
        format!("{}h ago", elapsed / 3600)
    } else {
        format!("{}d ago", elapsed / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> (tempfile::TempDir, Env) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        (tmp, env)
    }

    fn colored() -> Printer {
        Printer {
            color: true,
            theme: Theme::Dark,
        }
    }

    // ---- colour detection ----

    #[test]
    fn no_color_disables() {
        let (_t, env) = env();
        assert!(!detect_color_support(
            &env.clone().with_var("NO_COLOR", "1"),
            true
        ));
        assert!(!detect_color_support(&env.with_var("NO_COLOR", ""), true));
    }

    #[test]
    fn no_color_beats_force_color() {
        let (_t, env) = env();
        let env = env.with_var("NO_COLOR", "1").with_var("FORCE_COLOR", "3");
        assert!(!detect_color_support(&env, true));
    }

    #[test]
    fn force_color_enables_without_a_tty() {
        let (_t, env) = env();
        assert!(detect_color_support(
            &env.with_var("FORCE_COLOR", "1"),
            false
        ));
    }

    #[test]
    fn non_tty_disables() {
        let (_t, env) = env();
        assert!(!detect_color_support(&env, false));
    }

    #[test]
    fn dumb_term_disables() {
        let (_t, env) = env();
        assert!(!detect_color_support(&env.with_var("TERM", "dumb"), true));
    }

    /// With the overrides gone, the tty flag decides.
    #[test]
    fn detection_reaches_the_tty_flag() {
        let (_t, env) = env();
        let env = env.with_var("TERM", "xterm-256color");
        assert!(detect_color_support(&env, true));
        assert!(!detect_color_support(&env, false));
    }

    #[test]
    fn windows_ignores_term_once_vt_is_on() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Windows).with_var("TERM", "dumb");
        assert!(detect_color_support(&env, true));
    }

    /// The decision is made once: a printer keeps it whatever the environment
    /// does afterwards (Python's cached `colors_enabled`).
    #[test]
    fn a_printer_keeps_its_decision() {
        let (_t, env) = env();
        let p = Printer::detect(&env.clone().with_var("FORCE_COLOR", "1"), false);
        let _later = env.without_var("FORCE_COLOR");
        assert!(p.color);
    }

    // ---- styling ----

    #[test]
    fn plain_printer_leaves_text_alone() {
        let p = Printer::default();
        for s in [
            p.accent("hello"),
            p.muted("hello"),
            p.dimmed("hello"),
            p.bolded("hello"),
            p.bold_accent("hello"),
            p.yellowed("hello"),
        ] {
            assert_eq!(s, "hello");
        }
    }

    #[test]
    fn colored_styles_use_the_dark_palette() {
        let p = colored();
        assert_eq!(p.accent("X"), "\x1b[38;5;173mX\x1b[0m");
        assert_eq!(p.muted("org name"), "\x1b[38;5;250morg name\x1b[0m");
        assert_eq!(p.dimmed("secondary"), "\x1b[2msecondary\x1b[0m");
        assert_eq!(p.bolded("header"), "\x1b[1mheader\x1b[0m");
        assert_eq!(
            p.bold_accent("(active)"),
            "\x1b[1m\x1b[38;5;173m(active)\x1b[0m"
        );
    }

    #[test]
    fn forced_turns_colours_on() {
        let p = Printer::default().forced();
        assert_eq!(p.accent("X"), "\x1b[38;5;173mX\x1b[0m");
    }

    // ---- themes ----

    #[test]
    fn light_theme_changes_accent() {
        let p = colored().with_theme("light");
        assert!(p.accent("x").contains("38;2;149;76;42"));
        assert!(p.with_theme("dark").accent("x").contains("38;5;173"));
    }

    #[test]
    fn light_theme_error_uses_light_red() {
        let mut out = Vec::new();
        colored().with_theme("light").error_to(&mut out, "boom");
        assert!(String::from_utf8(out).unwrap().contains("38;2;173;49;40"));
    }

    #[test]
    fn unknown_theme_falls_back_to_dark() {
        assert!(
            colored()
                .with_theme("bogus")
                .accent("x")
                .contains("38;5;173")
        );
    }

    // ---- line printers ----

    #[test]
    fn error_line_plain_and_colored() {
        let mut out = Vec::new();
        Printer::default().error_to(&mut out, "something failed");
        assert_eq!(out, b"something failed\n");
        let mut out = Vec::new();
        colored().error_to(&mut out, "something failed");
        assert!(String::from_utf8(out).unwrap().contains("\x1b[31m"));
    }

    #[test]
    fn warning_line_plain_and_colored() {
        let mut out = Vec::new();
        Printer::default().warning_to(&mut out, "be careful");
        assert_eq!(out, b"be careful\n");
        let mut out = Vec::new();
        colored().warning_to(&mut out, "be careful");
        assert_eq!(out, b"\x1b[33mbe careful\x1b[0m\n");
    }

    // ---- display helpers (test_process_detection.py) ----

    #[test]
    fn entrypoint_labels_known_and_unknown() {
        for (entrypoint, want) in [
            ("cli", "CLI"),
            ("claude-vscode", "VS Code"),
            ("claude-desktop", "Desktop"),
            ("sdk-cli", "SDK"),
            ("mcp", "MCP"),
            ("unknown-thing", "unknown-thing"),
        ] {
            assert_eq!(entrypoint_label(entrypoint), want);
        }
        assert_eq!(ide_short_name("Visual Studio Code"), "VS Code");
        assert_eq!(ide_short_name("Cursor"), "Cursor");
    }

    #[test]
    fn abbreviate_path_replaces_home() {
        let (_t, env) = env();
        let home = env.home.to_string_lossy().into_owned();
        assert_eq!(
            abbreviate_path(&env, &format!("{home}/projects/foo")),
            "~/projects/foo"
        );
        assert_eq!(abbreviate_path(&env, "/opt/data/bar"), "/opt/data/bar");
        assert_eq!(abbreviate_path(&env, &home), "~");
    }

    #[test]
    fn format_age_buckets() {
        let (_t, env) = env();
        let now_ms = (crate::oauth::epoch_secs(env.clock.now()) * 1000.0) as i64;
        assert_eq!(format_age(&env, now_ms), "just now");
        assert_eq!(format_age(&env, now_ms - 300_000), "5m ago");
        assert_eq!(format_age(&env, now_ms - 7_200_000), "2h ago");
        assert_eq!(format_age(&env, now_ms - 172_800_000), "2d ago");
    }
}
