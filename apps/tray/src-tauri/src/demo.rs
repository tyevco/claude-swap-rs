//! The demo build's screenshot tour (`--demo-tour <dir>`, the `demo` feature).
//!
//! Shows each dashboard view in the light and the dark theme, in turn. For
//! every step it writes `<dir>/ready-<view>-<theme>` and waits (up to 30 s)
//! for `<dir>/done-<view>-<theme>`, so a capture script outside the app
//! (`import` under Xvfb, PowerShell on Windows) can take the window. On macOS
//! it also saves the web view's own snapshot as
//! `<dir>/macos-<view>-<theme>.tiff` (WebKit's `takeSnapshot`, which needs
//! no screen-recording permission) and moves on without waiting. The app
//! quits after the last step.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager, Runtime};

/// The dashboard's views, by the names the menus navigate with.
const VIEWS: &[&str] = &["overview", "switch", "watch", "auto", "settings"];
const THEMES: &[&str] = &["light", "dark"];
/// Time for a view to fetch and render before its capture.
const SETTLE: Duration = Duration::from_secs(3);
const HANDSHAKE: Duration = Duration::from_secs(30);

/// The tour's directory, when the arguments ask for one.
pub fn tour_dir<S: AsRef<str>>(args: &[S]) -> Option<PathBuf> {
    let at = args.iter().position(|a| a.as_ref() == "--demo-tour")?;
    args.get(at + 1).map(|d| PathBuf::from(d.as_ref()))
}

/// Run the tour on the calling (worker) thread.
/// `show` opens a view; `theme` sets the dashboard's theme setting.
pub fn run<R: Runtime>(
    app: &AppHandle<R>,
    dir: &Path,
    show: impl Fn(&AppHandle<R>, &str),
    theme: impl Fn(&AppHandle<R>, &str),
) {
    let _ = std::fs::create_dir_all(dir);
    // Let the first snapshot land.
    std::thread::sleep(SETTLE * 2);
    for scheme in THEMES {
        theme(app, scheme);
        for view in VIEWS {
            show(app, view);
            std::thread::sleep(SETTLE);
            let name = format!("{view}-{scheme}");
            if cfg!(target_os = "macos") {
                snapshot(app, &dir.join(format!("macos-{name}.tiff")));
            } else {
                let _ = std::fs::write(dir.join(format!("ready-{name}")), b"");
                let done = dir.join(format!("done-{name}"));
                let start = Instant::now();
                while !done.exists() && start.elapsed() < HANDSHAKE {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
    let _ = std::fs::write(dir.join("finished"), b"");
    app.exit(0);
}

/// Save the web view's snapshot as TIFF at `path`, waiting for it.
#[cfg(target_os = "macos")]
fn snapshot<R: Runtime>(app: &AppHandle<R>, path: &Path) {
    use block2::RcBlock;
    use objc2_app_kit::NSImage;
    use objc2_foundation::NSError;
    use objc2_web_kit::WKWebView;

    let Some(window) = app.get_webview_window(crate::app::WINDOW) else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let path = path.to_path_buf();
    let _ = window.with_webview(move |wv| {
        let tx = tx.clone();
        let path = path.clone();
        let block = RcBlock::new(move |image: *mut NSImage, _error: *mut NSError| {
            // SAFETY: WebKit passes a valid image or null.
            if let Some(image) = unsafe { image.as_ref() }
                && let Some(tiff) = image.TIFFRepresentation()
            {
                let _ = std::fs::write(&path, tiff.to_vec());
            }
            let _ = tx.send(());
        });
        // SAFETY: on macOS `inner()` is the window's WKWebView, and this
        // closure runs on the main thread, as WebKit requires.
        unsafe {
            let webview: &WKWebView = &*(wv.inner() as *const WKWebView);
            webview.takeSnapshotWithConfiguration_completionHandler(None, &block);
        }
    });
    let _ = rx.recv_timeout(Duration::from_secs(10));
}

#[cfg(not(target_os = "macos"))]
fn snapshot<R: Runtime>(_app: &AppHandle<R>, _path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tour_dir_reads_the_argument_after_the_flag() {
        assert_eq!(
            tour_dir(&["--dashboard", "--demo-tour", "/tmp/x"]),
            Some(PathBuf::from("/tmp/x"))
        );
        assert_eq!(tour_dir(&["--demo-tour"]), None);
        assert_eq!(tour_dir::<&str>(&[]), None);
    }
}
