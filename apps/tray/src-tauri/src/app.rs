//! The Tauri wiring: the tray icon and its menu, the dashboard window, the
//! worker threads and the commands the dashboard invokes. Everything that
//! decides something lives in the other modules; this one moves data between
//! them and the UI.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tauri::image::Image;
use tauri::menu::{
    AboutMetadata, CheckMenuItem, IsMenuItem, Menu, MenuItem, MenuItemKind, PredefinedMenuItem,
    Submenu,
};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, Runtime, State, WindowEvent};
#[cfg(not(feature = "demo"))]
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_updater::UpdaterExt;

use crate::app_menu::{self, AppMenuInput, ServiceMenu};
use crate::format;
use crate::launch::{self, View};
use crate::menu_model::{self, Action, MenuInput, Node, Predefined};
use crate::state::{Core, LogEntry};
use crate::update::{self, ServiceFix, ServicePlan, UpdateView, Updates};
use crate::view::{EngineView, SnapshotView};

const TRAY_ID: &str = "cswap";
pub(crate) const WINDOW: &str = "main";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where the dashboard should go: a view, and optionally a dialog to open
/// (`add-token`, `remove` with the account number).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Intent {
    pub view: &'static str,
    pub dialog: Option<&'static str>,
    pub number: Option<String>,
}

/// Wakes the refresh thread early; `full` marks an explicit user refresh.
#[derive(Default)]
struct Refresher {
    request: Mutex<Option<bool>>,
    cv: Condvar,
}

impl Refresher {
    fn request(&self, full: bool) {
        let mut r = lock(&self.request);
        *r = Some(r.unwrap_or(false) || full);
        self.cv.notify_all();
    }

    /// Wait for a request or the timeout; returns whether a full pass was asked.
    fn wait(&self, timeout: Duration) -> bool {
        let guard = lock(&self.request);
        let (mut guard, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |r| r.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.take().unwrap_or(false)
    }
}

/// State shared by the tray, the threads and the commands.
#[derive(Default)]
pub struct Shared {
    core: OnceLock<Arc<Core>>,
    startup_error: Mutex<Option<String>>,
    intent: Mutex<Option<Intent>>,
    refresher: Refresher,
    /// The title and health row last drawn, so the sync tick redraws only on
    /// a change.
    drawn: Mutex<Option<(String, String, bool)>>,
    /// The application menu last set, so it is rebuilt only on a change.
    app_menu: Mutex<Option<Vec<Node>>>,
    /// Self-update state ([`update`]).
    updates: Mutex<Updates>,
    /// The update the last check found, ready to install.
    pending: Mutex<Option<tauri_plugin_updater::Update>>,
}

impl Shared {
    fn core(&self) -> Result<Arc<Core>, String> {
        if let Some(core) = self.core.get() {
            return Ok(core.clone());
        }
        Err(lock(&self.startup_error)
            .clone()
            .unwrap_or_else(|| "cswap is starting".into()))
    }
}

type SharedState<'a> = State<'a, Arc<Shared>>;

pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first_view = launch::requested_view(&args);
    let shared = Arc::new(Shared::default());
    let env = cswap_core::Env::from_process();
    *lock(&shared.updates) = Updates::new(
        env!("CARGO_PKG_VERSION"),
        update::install_support(
            env.platform,
            cfg!(debug_assertions),
            env.var_nonempty("APPIMAGE").is_some(),
        ),
    );
    let builder = tauri::Builder::default();
    // A demo build runs beside a real install: it neither hands off to a
    // running app nor registers a login item.
    #[cfg(not(feature = "demo"))]
    let builder = builder
        // First, so a second launch exits before anything else starts.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            let args = argv.get(1..).unwrap_or_default();
            let quiet = args.iter().any(|a| a == "--tray" || a == "--autostart");
            if let Some(view) = launch::requested_view(args).or((!quiet).then_some(View::Overview))
            {
                show(app, intent(view));
            }
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ));
    builder
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(shared)
        .invoke_handler(tauri::generate_handler![
            status,
            take_intent,
            snapshot,
            refresh,
            switch_to,
            switch,
            set_policy,
            get_settings,
            set_setting,
            login,
            add_from_current,
            add_token,
            remove,
            history,
            open_log,
            auto_log,
            watch_auto,
            set_auto_switch,
            hide_window,
            service_action,
            check_once,
            update_status,
            check_update,
            install_update,
        ])
        .setup(move |app| {
            setup(app, first_view)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the dashboard hides it; the tray keeps running.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                hide(window.app_handle());
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building the cswap tray app")
        .run(|_app, event| {
            // No window open is not a reason to quit; Quit in the menu is.
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event
                && code.is_none()
            {
                api.prevent_exit();
            }
        });
}

fn intent(view: View) -> Intent {
    Intent {
        view: view.as_str(),
        dialog: None,
        number: None,
    }
}

fn setup(app: &mut tauri::App, first_view: Option<View>) -> Result<(), Box<dyn std::error::Error>> {
    // A tray app: no Dock icon, no Cmd-Tab entry; the dashboard still opens.
    #[cfg(target_os = "macos")]
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);

    let starting = MenuItem::with_id(app, "starting", "Starting…", false, None::<&str>)?;
    let quit = MenuItem::with_id(app, Action::Quit.id(), "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&starting, &quit])?;
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(Image::from_bytes(include_bytes!("../icons/tray.png"))?)
        .icon_as_template(true)
        .tooltip("cswap")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
        .build(app)?;

    if let Some(view) = first_view {
        show(app.handle(), intent(view));
    }
    let handle = app.handle().clone();
    std::thread::Builder::new()
        .name("cswap-start".into())
        .spawn(move || start(handle))?;
    Ok(())
}

fn shared<R: Runtime>(app: &AppHandle<R>) -> Arc<Shared> {
    app.state::<Arc<Shared>>().inner().clone()
}

/// Open the account store, start the engine when auto-switch is on, and
/// start the worker threads. Runs on its own thread: opening blocks.
fn start<R: Runtime>(app: AppHandle<R>) {
    let shared = shared(&app);
    #[cfg(feature = "demo")]
    let opened = Core::open_demo();
    #[cfg(not(feature = "demo"))]
    let opened = Core::open();
    let core = match opened {
        Ok(core) => core,
        Err(e) => {
            log::error!(target: "cswap::tray", "could not open the account store: {e}");
            notify(&app, "cswap could not start", &e);
            *lock(&shared.startup_error) = Some(e.clone());
            let _ = app.emit("core-error", e);
            draw_error(&app);
            return;
        }
    };
    let _ = shared.core.set(core.clone());
    // Before the engine: an installed background service hosts auto-switch.
    core.check_service();
    service_after_update(&app, &core);
    lock(&shared.updates).set_service_note(update::service_note(&service_plan(&core)));
    if let Err(e) = core.ensure_engine() {
        notify(&app, "Auto-switch failed to start", &e);
    }
    let _ = app.emit("core-ready", ());
    draw(&app, &core);

    #[cfg(feature = "demo")]
    if let Some(dir) = crate::demo::tour_dir(&std::env::args().collect::<Vec<_>>()) {
        let a = app.clone();
        let _ = std::thread::Builder::new()
            .name("cswap-demo-tour".into())
            .spawn(move || {
                crate::demo::run(
                    &a,
                    &dir,
                    |app, view| show(app, view_intent(view)),
                    |app, theme| {
                        if let Ok(core) = app.state::<Arc<Shared>>().core() {
                            let _ = core.update_settings(|s| {
                                let _ = s.set("theme", &Value::from(theme));
                            });
                            changed(app, &core);
                        }
                    },
                )
            });
    }
    let (a, c) = (app.clone(), core.clone());
    let _ = std::thread::Builder::new()
        .name("cswap-refresh".into())
        .spawn(move || refresh_loop(a, c));
    let (a, c) = (app.clone(), core.clone());
    let _ = std::thread::Builder::new()
        .name("cswap-updates".into())
        .spawn(move || update_loop(a, c));
    let _ = std::thread::Builder::new()
        .name("cswap-sync".into())
        .spawn(move || sync_loop(app, core));
}

/// Display refresh on the user's interval, or sooner on request.
fn refresh_loop<R: Runtime>(app: AppHandle<R>, core: Arc<Core>) {
    let shared = shared(&app);
    let mut full = false;
    loop {
        refresh_now(&app, &core, full);
        let interval = Duration::from_secs(core.settings().refresh_interval);
        full = shared.refresher.wait(interval);
    }
}

fn refresh_now<R: Runtime>(app: &AppHandle<R>, core: &Core, full: bool) -> Option<SnapshotView> {
    match core.refresh(full)? {
        Ok((snap, notice)) => {
            let view = core.view(&snap);
            let _ = app.emit("snapshot", &view);
            if let Some(n) = notice {
                notify(app, &n.title, &n.body);
            }
            draw(app, core);
            Some(view)
        }
        Err(e) => {
            // Keep the last good snapshot rather than blanking the menu.
            log::debug!(target: "cswap::tray", "snapshot failed: {e}");
            None
        }
    }
}

/// Once a second: switches made elsewhere, engine events, and the title's
/// countdown and health row.
fn sync_loop<R: Runtime>(app: AppHandle<R>, core: Arc<Core>) {
    let shared = shared(&app);
    let mut tick: u64 = 0;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        tick += 1;
        if core.active_changed() {
            shared.refresher.request(false);
        }
        // The background service: its state every few seconds, its log
        // (decisions and notifications) every tick.
        if tick.is_multiple_of(SERVICE_CHECK_TICKS) {
            let check = core.check_service();
            if check.took_over {
                notify(
                    &app,
                    "Auto-switch moved to the background service",
                    "The background service is running auto-switch, so this app stopped its own \
                     engine.",
                );
            }
            if check.changed {
                let _ = app.emit("engine", core.engine_view());
                draw(&app, &core);
                shared.refresher.request(false);
            }
        }
        let from_service = core.drain_service_log();
        for entry in &from_service.entries {
            let _ = app.emit("engine-event", entry);
        }
        for n in &from_service.notices {
            notify(&app, &n.title, &n.body);
        }
        if from_service.switched {
            shared.refresher.request(false);
        }
        let drained = core.drain_engine();
        for entry in &drained.entries {
            let _ = app.emit("engine-event", entry);
        }
        for n in &drained.notices {
            notify(&app, &n.title, &n.body);
        }
        if drained.switched || drained.stopped {
            shared.refresher.request(false);
        }
        if drained.stopped {
            let _ = app.emit("engine", core.engine_view());
            draw(&app, &core);
        } else {
            draw_if_changed(&app, &core);
        }
    }
}

/// Seconds between checks of the background service's state.
const SERVICE_CHECK_TICKS: u64 = 5;

fn notify<R: Runtime>(app: &AppHandle<R>, title: &str, body: &str) {
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log::debug!(target: "cswap::tray", "notification failed: {e}");
    }
}

fn show<R: Runtime>(app: &AppHandle<R>, intent: Intent) {
    *lock(&shared(app).intent) = Some(intent.clone());
    reveal(app);
    let _ = app.emit("navigate", intent);
}

/// Show the dashboard and bring it to the front. On macOS the app becomes a
/// regular app while the window is shown (a Dock icon and the menu bar's
/// application menus), and goes back to a menu-bar-only app when it hides.
fn reveal<R: Runtime>(app: &AppHandle<R>) {
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    #[cfg(target_os = "macos")]
    let _ = app.show();
    redraw(app);
}

/// Hide the dashboard to the tray (the close button, Cmd/Ctrl+W, Esc, the
/// Hide button and the menus all land here).
fn hide<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.hide();
        let _ = window.emit("window-hidden", ());
    }
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    redraw(app);
}

fn window_visible<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.get_webview_window(WINDOW)
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false)
}

/// Redraw the menus off the calling thread (drawing reads files).
fn redraw<R: Runtime>(app: &AppHandle<R>) {
    if let Some(core) = shared(app).core.get().cloned() {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || draw(&app, &core));
    }
}

// -- tray rendering ------------------------------------------------------------

fn title_and_health(core: &Core) -> (String, String, bool) {
    let settings = core.settings();
    let (health, attention) = core.health();
    let snap = core.cached_snapshot();
    let active = snap
        .as_ref()
        .and_then(|s| s.accounts.iter().find(|a| a.is_active));
    let title = format::format_title(active, &settings, core.now(), attention);
    (title, health, attention)
}

fn draw_if_changed<R: Runtime>(app: &AppHandle<R>, core: &Core) {
    let now = title_and_health(core);
    let drawn = lock(&shared(app).drawn).clone();
    match drawn {
        // The health row's text and the title change on their own (ages,
        // countdowns); the menu is rebuilt for either.
        Some(prev) if prev == now => {}
        _ => draw(app, core),
    }
}

/// Rebuild the tray menu and title from the core's current state. The data is
/// gathered here (blocking reads); the menu is built on the main thread.
fn draw<R: Runtime>(app: &AppHandle<R>, core: &Core) {
    let (title, health, attention) = title_and_health(core);
    *lock(&shared(app).drawn) = Some((title.clone(), health.clone(), attention));
    let settings = core.settings();
    let snap = core.cached_snapshot();
    let history = core.history();
    let auto = core.autoswitch_settings();
    let start_at_login = start_at_login(app);
    let svc = core.service_status();
    let offer = lock(&shared(app).updates).menu_offer();
    let service = (
        svc.as_ref().is_some_and(|s| s.installed),
        svc.as_ref().is_some_and(|s| s.running),
    );
    let nodes = menu_model::build(&MenuInput {
        snapshot: snap.as_ref(),
        settings: &settings,
        health: (health, attention),
        threshold: auto.threshold,
        start_at_login,
        service,
        window_visible: window_visible(app),
        history: &history,
        now: core.now(),
        update: offer.as_ref().map(|(v, i)| (v.as_str(), *i)),
    });
    let app_nodes = app_menu::build(&AppMenuInput {
        snapshot: snap.as_ref(),
        settings: &settings,
        strategy: &auto.strategy,
        strategies: cswap_core::settings::AUTOSWITCH_STRATEGIES,
        service: ServiceMenu {
            installed: service.0,
            running: service.1,
            pid: svc.as_ref().and_then(|s| s.pid),
        },
        macos: cfg!(target_os = "macos"),
        update: offer.as_ref().map(|(v, i)| (v.as_str(), *i)),
    });
    apply(app, nodes, title);
    apply_app_menu(app, app_nodes);
}

/// Set the application menu when it differs from the one last set.
fn apply_app_menu<R: Runtime>(app: &AppHandle<R>, nodes: Vec<Node>) {
    {
        let shared = shared(app);
        let mut last = lock(&shared.app_menu);
        if last.as_ref() == Some(&nodes) {
            return;
        }
        *last = Some(nodes.clone());
    }
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let mut counter = 0;
        let built = build_items(&handle, &nodes, &mut counter).and_then(|items| {
            let refs: Vec<&dyn IsMenuItem<R>> =
                items.iter().map(|i| i as &dyn IsMenuItem<R>).collect();
            Menu::with_items(&handle, &refs)
        });
        match built {
            // App-wide: the macOS menu bar; on Windows and Linux, the
            // dashboard window's menu bar.
            Ok(menu) => {
                let _ = handle.set_menu(menu);
            }
            Err(e) => {
                log::warn!(target: "cswap::tray", "could not build the application menu: {e}");
                *lock(&shared(&handle).app_menu) = None;
            }
        }
    });
}

fn draw_error<R: Runtime>(app: &AppHandle<R>) {
    let error = lock(&shared(app).startup_error).clone().unwrap_or_default();
    let nodes = vec![
        Node::Item {
            label: format!("⚠ {}", format::menu_note(&error, 60)),
            action: None,
            checked: None,
        },
        Node::Separator,
        Node::Item {
            label: "Quit".into(),
            action: Some(Action::Quit),
            checked: None,
        },
    ];
    apply(app, nodes, "⚠".into());
}

fn apply<R: Runtime>(app: &AppHandle<R>, nodes: Vec<Node>, title: String) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(tray) = handle.tray_by_id(TRAY_ID) else {
            return;
        };
        let mut counter = 0;
        match build_items(&handle, &nodes, &mut counter).and_then(|items| {
            let refs: Vec<&dyn IsMenuItem<R>> =
                items.iter().map(|i| i as &dyn IsMenuItem<R>).collect();
            Menu::with_items(&handle, &refs)
        }) {
            Ok(menu) => {
                let _ = tray.set_menu(Some(menu));
            }
            Err(e) => log::warn!(target: "cswap::tray", "could not build the tray menu: {e}"),
        }
        // macOS draws a title beside the icon; elsewhere it is the tooltip.
        #[cfg(target_os = "macos")]
        let _ = tray.set_title(Some(title.as_str()));
        let _ = tray.set_tooltip(Some(format::tooltip(&title)));
    });
}

fn build_items<R: Runtime>(
    app: &AppHandle<R>,
    nodes: &[Node],
    counter: &mut usize,
) -> tauri::Result<Vec<MenuItemKind<R>>> {
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        out.push(match node {
            Node::Separator => PredefinedMenuItem::separator(app)?.kind(),
            Node::Item {
                label,
                action,
                checked,
            } => {
                let enabled = action.is_some();
                let id = action.as_ref().map(Action::id).unwrap_or_else(|| {
                    *counter += 1;
                    format!("inert-{counter}")
                });
                match checked {
                    Some(c) => {
                        CheckMenuItem::with_id(app, id, label, enabled, *c, None::<&str>)?.kind()
                    }
                    None => MenuItem::with_id(app, id, label, enabled, None::<&str>)?.kind(),
                }
            }
            Node::Submenu { label, children } => {
                let items = build_items(app, children, counter)?;
                let refs: Vec<&dyn IsMenuItem<R>> =
                    items.iter().map(|i| i as &dyn IsMenuItem<R>).collect();
                Submenu::with_items(app, label, true, &refs)?.kind()
            }
            Node::Shortcut {
                label,
                action,
                accel,
            } => MenuItem::with_id(app, action.id(), label, true, Some(*accel))?.kind(),
            Node::Predefined(p) => predefined(app, *p)?.kind(),
        });
    }
    Ok(out)
}

fn predefined<R: Runtime>(
    app: &AppHandle<R>,
    p: Predefined,
) -> tauri::Result<PredefinedMenuItem<R>> {
    match p {
        Predefined::About => PredefinedMenuItem::about(
            app,
            Some("About cswap"),
            Some(AboutMetadata {
                name: Some("cswap".into()),
                version: Some(env!("CARGO_PKG_VERSION").into()),
                website: Some(app_menu::DOCS_URL.into()),
                ..Default::default()
            }),
        ),
        Predefined::Hide => PredefinedMenuItem::hide(app, Some("Hide cswap")),
        Predefined::HideOthers => PredefinedMenuItem::hide_others(app, None),
        Predefined::ShowAll => PredefinedMenuItem::show_all(app, None),
        Predefined::Undo => PredefinedMenuItem::undo(app, None),
        Predefined::Redo => PredefinedMenuItem::redo(app, None),
        Predefined::Cut => PredefinedMenuItem::cut(app, None),
        Predefined::Copy => PredefinedMenuItem::copy(app, None),
        Predefined::Paste => PredefinedMenuItem::paste(app, None),
        Predefined::SelectAll => PredefinedMenuItem::select_all(app, None),
    }
}

// -- menu actions --------------------------------------------------------------

fn on_menu<R: Runtime>(app: &AppHandle<R>, id: &str) {
    let Some(action) = Action::parse(id) else {
        return;
    };
    if action == Action::Quit {
        if let Some(core) = shared(app).core.get() {
            core.engine.stop();
        }
        app.exit(0);
        return;
    }
    // Window actions need no core and run at once.
    match &action {
        Action::HideDashboard => return hide(app),
        Action::BringToFront => return reveal(app),
        Action::Minimize => {
            if let Some(w) = app.get_webview_window(WINDOW) {
                let _ = w.minimize();
            }
            return;
        }
        Action::OpenSettings => return show(app, view_intent("settings")),
        Action::Navigate(v) => return show(app, view_intent(v)),
        Action::OpenDocs => return open_url(app, app_menu::DOCS_URL),
        _ => {}
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let shared = shared(&app);
        let Ok(core) = shared.core() else {
            return;
        };
        handle_action(&app, &shared, &core, action);
    });
}

/// An intent for a view named by a menu action (unknown names: the overview).
fn view_intent(name: &str) -> Intent {
    Intent {
        view: launch::view_name(name).unwrap_or("overview"),
        dialog: None,
        number: None,
    }
}

fn notify_result<R: Runtime>(app: &AppHandle<R>, result: Result<String, String>) -> bool {
    match result {
        Ok(_) => true,
        Err(e) => {
            notify(app, "cswap", &e);
            false
        }
    }
}

fn notify_switched<R: Runtime>(app: &AppHandle<R>) {
    notify(
        app,
        "Account switched",
        "Switch takes effect within ~30s — restart Claude Code to apply immediately.",
    );
}

fn handle_action<R: Runtime>(
    app: &AppHandle<R>,
    shared: &Shared,
    core: &Arc<Core>,
    action: Action,
) {
    let current = |num: &str| {
        core.cached_snapshot()
            .and_then(|s| s.accounts.into_iter().find(|a| a.number == num))
    };
    let settings_change = |f: &dyn Fn(&mut crate::settings::TraySettings)| {
        if let Err(e) = core.update_settings(f) {
            notify(app, "cswap", &e);
        }
    };
    match action {
        Action::ToggleService => {
            let a = if core.service_hosts() {
                Action::ServiceUninstall
            } else {
                Action::ServiceInstall
            };
            service_notice(app, core, &a);
        }
        Action::ServiceInstall
        | Action::ServiceUninstall
        | Action::ServiceStart
        | Action::ServiceStop
        | Action::ServiceRestart => service_notice(app, core, &action),
        Action::Strategy(name) => {
            if let Err(e) = core.set_core_setting("autoswitch.strategy", &name) {
                notify(app, "cswap", &format!("Couldn't set the strategy: {e}"));
            }
        }
        Action::RunCheckNow => {
            for entry in core.check_once() {
                let _ = app.emit("engine-event", &entry);
            }
            show(app, intent(View::Auto));
        }
        Action::RestartEngine => {
            if let Err(e) = core.engine.start(false) {
                notify(app, "Auto-switch failed to start", &e);
            }
        }
        Action::SwitchTo(n) => {
            if notify_result(app, core.switch_to(&n)) {
                notify_switched(app);
            }
        }
        Action::Rotate | Action::Best | Action::NextAvailable => {
            let strategy = match action {
                Action::Rotate => "rotate",
                Action::Best => "best",
                _ => "next-available",
            };
            if notify_result(app, core.switch(strategy)) {
                notify_switched(app);
            }
        }
        Action::AddSignIn => {
            if let Err(e) = core.open_login_terminal() {
                notify(app, "cswap", &e);
            }
        }
        Action::AddCurrent | Action::RefreshCredentials => {
            notify_result(app, core.add_from_current());
        }
        Action::AddToken => show(
            app,
            Intent {
                view: View::Overview.as_str(),
                dialog: Some("add-token"),
                number: None,
            },
        ),
        Action::Remove(n) => show(
            app,
            Intent {
                view: View::Overview.as_str(),
                dialog: Some("remove"),
                number: Some(n),
            },
        ),
        Action::ToggleDisabled(n) => {
            let on = !current(&n).is_some_and(|a| a.disabled);
            notify_result(app, core.set_policy(&n, "disabled", &json!(on)));
        }
        Action::ToggleFallback(n) => {
            let on = !current(&n).is_some_and(|a| a.fallback);
            notify_result(app, core.set_policy(&n, "fallback", &json!(on)));
        }
        Action::OpenLog => {
            if let Err(e) = core.open_log() {
                notify(app, "cswap", &e);
            }
        }
        Action::ToggleShowName => settings_change(&|s| s.show_account_name = !s.show_account_name),
        Action::TitlePct(mode) => settings_change(&|s| s.title_pct = mode.clone()),
        Action::ToggleTitleScoped => settings_change(&|s| s.title_scoped = !s.title_scoped),
        Action::ToggleTitleCountdown => {
            settings_change(&|s| s.title_countdown = !s.title_countdown)
        }
        Action::Interval(secs) => settings_change(&|s| s.refresh_interval = secs),
        Action::ToggleAutoSwitch => {
            let on = !core.settings().auto_switch_enabled;
            if let Err(e) = core.set_auto_switch(on, false) {
                notify(app, "Auto-switch failed to start", &e);
            }
            let _ = app.emit("engine", core.engine_view());
        }
        Action::Threshold(pct) => {
            if let Err(e) = core.set_core_setting("autoswitch.threshold", &pct.to_string()) {
                notify(app, "cswap", &format!("Couldn't set threshold: {e}"));
            }
        }
        Action::ToggleStartAtLogin => {
            if let Err(e) = set_start_at_login(app, !start_at_login(app)) {
                notify(app, "cswap", &e);
            }
        }
        Action::OpenDashboard => show(app, intent(View::Overview)),
        Action::CheckForUpdates => {
            let view = check_for_updates(app, core, true);
            match view.phase {
                update::Phase::Available => show(app, view_intent("settings")),
                update::Phase::Checking | update::Phase::Installing => {}
                update::Phase::UpToDate => notify(
                    app,
                    "cswap is up to date",
                    &format!("You have the latest version, {}.", view.current),
                ),
                _ => notify(
                    app,
                    "Couldn't check for updates",
                    view.error.as_deref().unwrap_or("Try again later."),
                ),
            }
        }
        Action::InstallUpdate => {
            if let Err(e) = install_update_now(app, core) {
                notify(app, "Update failed", &e);
            }
        }
        Action::RefreshNow => shared.refresher.request(true),
        Action::Quit
        | Action::HideDashboard
        | Action::BringToFront
        | Action::Minimize
        | Action::OpenSettings
        | Action::Navigate(_)
        | Action::OpenDocs => {}
    }
    after_change(app, shared, core);
}

fn open_url<R: Runtime>(app: &AppHandle<R>, url: &str) {
    let (cmd, args) = launch::open_url_command(cswap_core::Env::from_process().platform, url);
    if let Err(e) = std::process::Command::new(&cmd).args(&args).spawn() {
        notify(app, "cswap", &format!("{cmd}: {e}"));
    }
}

// -- updates -------------------------------------------------------------------

/// How long a check may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the download may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// The first automatic check waits this long after launch.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10);

fn update_view<R: Runtime>(app: &AppHandle<R>) -> UpdateView {
    let shared = shared(app);
    let auto = shared
        .core
        .get()
        .is_some_and(|c| c.settings().check_for_updates);
    lock(&shared.updates).view(auto)
}

fn emit_update<R: Runtime>(app: &AppHandle<R>) {
    let _ = app.emit("update", update_view(app));
    redraw(app);
}

/// The `cswap` installed beside this app's executable.
fn bundled_cli() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    update::bundled_cli(exe.parent(), cswap_core::Env::from_process().platform)
}

fn service_plan(core: &Core) -> ServicePlan {
    update::service_plan(core.service_status().as_ref(), bundled_cli().as_deref())
}

/// Automatic checks: release builds only, while the setting is on.
fn update_loop<R: Runtime>(app: AppHandle<R>, core: Arc<Core>) {
    if cfg!(debug_assertions) || cfg!(feature = "demo") {
        return;
    }
    let shared = shared(&app);
    std::thread::sleep(FIRST_CHECK_DELAY);
    loop {
        if core.settings().check_for_updates && lock(&shared.updates).due(core.now()) {
            check_for_updates(&app, &core, false);
        }
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// Look for a newer release (blocking). A failure is recorded in the view and
/// logged; only a check the user asked for reports it. An update found by an
/// automatic check is announced once per version.
fn check_for_updates<R: Runtime>(app: &AppHandle<R>, core: &Core, manual: bool) -> UpdateView {
    let shared = shared(app);
    {
        let mut updates = lock(&shared.updates);
        if !updates.begin_check(core.now()) {
            drop(updates);
            return update_view(app);
        }
        updates.set_service_note(update::service_note(&service_plan(core)));
    }
    emit_update(app);
    let before_exit = shared.clone();
    let result = tauri::async_runtime::block_on(async {
        app.updater_builder()
            .timeout(CHECK_TIMEOUT)
            // Windows: the installer starts and this process exits at once.
            .on_before_exit(move || {
                if let Some(core) = before_exit.core.get() {
                    core.engine.stop();
                }
            })
            .build()?
            .check()
            .await
    });
    let announce = match result {
        Ok(found) => {
            let offer = found.as_ref().map(|u| (u.version.clone(), u.body.clone()));
            *lock(&shared.pending) = found;
            let mut updates = lock(&shared.updates);
            updates.checked(core.now(), offer);
            // A version the user saw by asking is not announced again.
            updates.announce().filter(|_| !manual)
        }
        Err(e) => {
            log::info!(target: "cswap::tray", "update check failed: {e}");
            lock(&shared.updates).check_failed(core.now(), e.to_string());
            None
        }
    };
    if let Some(version) = announce {
        notify(
            app,
            &format!("cswap {version} is available"),
            "Install it from the dashboard or the menu; cswap restarts on the new version.",
        );
    }
    emit_update(app);
    update_view(app)
}

/// Download, verify and install the update on offer, then relaunch (blocking;
/// on Windows the installer ends this process itself). Where this copy cannot
/// install it, the release page opens instead.
fn install_update_now<R: Runtime>(app: &AppHandle<R>, core: &Core) -> Result<(), String> {
    let shared = shared(app);
    let view = update_view(app);
    if view.version.is_some() && !view.installable {
        open_url(app, update::RELEASES_PAGE);
        return Ok(());
    }
    let Some(mut pending) = lock(&shared.pending).clone() else {
        return Err("No update is on offer; check for updates first.".into());
    };
    if !lock(&shared.updates).begin_install() {
        return Err("An update is already installing.".into());
    }
    emit_update(app);
    pending.timeout = Some(DOWNLOAD_TIMEOUT);

    // The service running the bundled cswap runs again on the new build once
    // the app relaunches; on Windows it must stop first, or the installer
    // cannot replace its executable.
    let restart_service = service_plan(core) == ServicePlan::Bundled { running: true };
    if restart_service {
        if let Err(e) = update::write_marker(&core.env, &core.switcher.backup_dir) {
            log::warn!(target: "cswap::tray", "could not record the service restart: {e}");
        }
        #[cfg(windows)]
        if let Err(e) = core.service_action(&Action::ServiceStop) {
            log::warn!(target: "cswap::tray", "could not stop the service for the update: {e}");
        }
    }

    let mut done: u64 = 0;
    let mut shown = None;
    let result = tauri::async_runtime::block_on(pending.download_and_install(
        |chunk, total| {
            done += chunk as u64;
            let pct = {
                let mut updates = lock(&shared.updates);
                updates.progress(done, total);
                updates.view(false).progress.map(|p| (p * 100.0) as u32)
            };
            if pct != shown {
                shown = pct;
                let _ = app.emit("update", update_view(app));
            }
        },
        || {},
    ));
    match result {
        Ok(()) => {
            log::info!(target: "cswap::tray", "update installed; relaunching");
            core.engine.stop();
            app.request_restart();
            Ok(())
        }
        Err(e) => {
            let error = e.to_string();
            log::warn!(target: "cswap::tray", "update failed: {error}");
            if restart_service {
                update::take_marker(&core.env, &core.switcher.backup_dir);
                #[cfg(windows)]
                if let Err(e) = core.service_action(&Action::ServiceStart) {
                    log::warn!(target: "cswap::tray", "could not start the service again: {e}");
                }
            }
            lock(&shared.updates).install_failed(error.clone());
            emit_update(app);
            Err(error)
        }
    }
}

/// After an update (or an install by hand): the background service, when it
/// runs this app's bundled cswap, is restarted onto this build.
fn service_after_update<R: Runtime>(app: &AppHandle<R>, core: &Core) {
    let marker = update::take_marker(&core.env, &core.switcher.backup_dir);
    let status = core.service_status();
    let plan = update::service_plan(status.as_ref(), bundled_cli().as_deref());
    let version = app.package_info().version.to_string();
    let fix = update::after_launch(
        &plan,
        marker,
        status.as_ref().and_then(|s| s.version.as_deref()),
        &version,
    );
    let action = match fix {
        Some(ServiceFix::Restart) => Action::ServiceRestart,
        Some(ServiceFix::Start) => Action::ServiceStart,
        None => return,
    };
    match core.service_action(&action) {
        Ok(_) => log::info!(target: "cswap::tray", "background service moved onto cswap {version}"),
        Err(e) => notify(
            app,
            "Background service",
            &format!("Couldn't restart the background service on cswap {version}: {e}"),
        ),
    }
}

/// Run a service action and say how it went.
fn service_notice<R: Runtime>(app: &AppHandle<R>, core: &Core, action: &Action) {
    match core.service_action(action) {
        Ok(msg) => notify(app, "Background service", &msg),
        Err(e) => notify(app, "Background service", &e),
    }
    let _ = app.emit("engine", core.engine_view());
}

/// Redraw now, and refresh the snapshot so the change shows everywhere.
fn after_change<R: Runtime>(app: &AppHandle<R>, shared: &Shared, core: &Core) {
    draw(app, core);
    let _ = app.emit("settings", settings_view(app, core));
    shared.refresher.request(false);
}

/// Whether the app starts at login (never, in a demo build).
fn start_at_login<R: Runtime>(app: &AppHandle<R>) -> bool {
    if cfg!(feature = "demo") {
        return false;
    }
    app.autolaunch().is_enabled().unwrap_or(false)
}

fn set_start_at_login<R: Runtime>(app: &AppHandle<R>, enabled: bool) -> Result<(), String> {
    if cfg!(feature = "demo") {
        return Err("Start at login is off in the demo build.".into());
    }
    let launcher = app.autolaunch();
    let result = if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    };
    result.map_err(|e| format!("Couldn't change Start at login: {e}"))
}

// -- commands ------------------------------------------------------------------

async fn blocking<T: Send + 'static>(
    state: &SharedState<'_>,
    f: impl FnOnce(Arc<Core>) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let core = state.core()?;
    tauri::async_runtime::spawn_blocking(move || f(core))
        .await
        .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusView {
    ready: bool,
    error: Option<String>,
}

#[tauri::command]
fn status(state: SharedState<'_>) -> StatusView {
    StatusView {
        ready: state.core.get().is_some(),
        error: lock(&state.startup_error).clone(),
    }
}

/// The view the dashboard was opened for, once.
#[tauri::command]
fn take_intent(state: SharedState<'_>) -> Option<Intent> {
    lock(&state.intent).take()
}

/// The current snapshot: a new pass (store-paced), or the last one while a
/// pass is running elsewhere.
#[tauri::command]
async fn snapshot(app: AppHandle, state: SharedState<'_>) -> Result<Option<SnapshotView>, String> {
    blocking(&state, move |core| {
        Ok(refresh_now(&app, &core, false)
            .or_else(|| core.cached_snapshot().map(|s| core.view(&s))))
    })
    .await
}

/// An explicit refresh (a full, store-governed pass).
#[tauri::command]
async fn refresh(app: AppHandle, state: SharedState<'_>) -> Result<Option<SnapshotView>, String> {
    blocking(&state, move |core| {
        Ok(
            refresh_now(&app, &core, true)
                .or_else(|| core.cached_snapshot().map(|s| core.view(&s))),
        )
    })
    .await
}

fn changed<R: Runtime>(app: &AppHandle<R>, core: &Core) {
    after_change(app, &shared(app), core);
}

#[tauri::command]
async fn switch_to(
    app: AppHandle,
    state: SharedState<'_>,
    number: String,
) -> Result<String, String> {
    blocking(&state, move |core| {
        let r = core.switch_to(&number);
        changed(&app, &core);
        r
    })
    .await
}

/// `rotate`, `best` or `next-available`.
#[tauri::command]
async fn switch(
    app: AppHandle,
    state: SharedState<'_>,
    strategy: String,
) -> Result<String, String> {
    blocking(&state, move |core| {
        let r = core.switch(&strategy);
        changed(&app, &core);
        r
    })
    .await
}

/// `field`: `disabled`, `fallback`, `threshold`, `priority` or `alias`.
#[tauri::command]
async fn set_policy(
    app: AppHandle,
    state: SharedState<'_>,
    number: String,
    field: String,
    value: Value,
) -> Result<String, String> {
    blocking(&state, move |core| {
        let r = core.set_policy(&number, &field, &value);
        changed(&app, &core);
        r
    })
    .await
}

fn settings_view<R: Runtime>(app: &AppHandle<R>, core: &Core) -> Value {
    let auto = core.autoswitch_settings();
    json!({
        "tray": core.settings(),
        "autoswitch": {
            "threshold": auto.threshold,
            "weeklyThreshold": auto.weekly_threshold,
            "strategy": auto.strategy,
            "intervalSeconds": auto.interval_seconds,
            "cooldownSeconds": auto.cooldown_seconds,
            "hysteresisPct": auto.hysteresis_pct,
            "model": auto.model,
        },
        "strategies": cswap_core::settings::AUTOSWITCH_STRATEGIES,
        "startAtLogin": start_at_login(app),
        "service": core.service_status().as_ref().map(crate::view::ServiceView::of),
        "logPath": core.log_path(),
    })
}

#[tauri::command]
async fn get_settings(app: AppHandle, state: SharedState<'_>) -> Result<Value, String> {
    blocking(&state, move |core| Ok(settings_view(&app, &core))).await
}

/// `tray.<field>` (a tray setting), `startAtLogin`, or a core dotted key such
/// as `autoswitch.threshold` (null unsets it).
#[tauri::command]
async fn set_setting(
    app: AppHandle,
    state: SharedState<'_>,
    key: String,
    value: Value,
) -> Result<Value, String> {
    blocking(&state, move |core| {
        let result = if let Some(field) = key.strip_prefix("tray.") {
            if field == "auto_switch_enabled" {
                core.set_auto_switch(value.as_bool().unwrap_or(false), false)
            } else {
                let mut rejected = None;
                core.update_settings(|s| rejected = s.set(field, &value).err())
                    .and_then(|_| rejected.map_or(Ok(()), Err))
            }
        } else if key == "startAtLogin" {
            set_start_at_login(&app, value.as_bool().unwrap_or(false))
        } else if value.is_null() {
            cswap_core::settings::unset_setting(&core.env, &core.switcher.backup_dir, &key)
                .map(|_| ())
                .map_err(|e| crate::state::error_text(&e))
                .and_then(|_| core.autoswitch_settings_changed())
        } else {
            let raw = match &value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            core.set_core_setting(&key, &raw)
        };
        changed(&app, &core);
        result.map(|_| settings_view(&app, &core))
    })
    .await
}

#[tauri::command]
async fn login(state: SharedState<'_>) -> Result<(), String> {
    blocking(&state, |core| core.open_login_terminal()).await
}

#[tauri::command]
async fn add_from_current(app: AppHandle, state: SharedState<'_>) -> Result<String, String> {
    blocking(&state, move |core| {
        let r = core.add_from_current();
        changed(&app, &core);
        r
    })
    .await
}

#[tauri::command]
async fn add_token(
    app: AppHandle,
    state: SharedState<'_>,
    email: String,
    token: String,
) -> Result<String, String> {
    blocking(&state, move |core| {
        let r = core.add_token(&email, &token);
        changed(&app, &core);
        r
    })
    .await
}

#[tauri::command]
async fn remove(app: AppHandle, state: SharedState<'_>, number: String) -> Result<String, String> {
    blocking(&state, move |core| {
        let r = core.remove(&number);
        changed(&app, &core);
        r
    })
    .await
}

#[tauri::command]
async fn history(state: SharedState<'_>) -> Result<Vec<String>, String> {
    blocking(&state, |core| Ok(core.history())).await
}

#[tauri::command]
async fn open_log(state: SharedState<'_>) -> Result<(), String> {
    blocking(&state, |core| core.open_log()).await
}

#[tauri::command]
async fn auto_log(state: SharedState<'_>) -> Result<Vec<LogEntry>, String> {
    blocking(&state, |core| Ok(core.log_entries())).await
}

/// The Auto view opened (`true`) or closed.
#[tauri::command]
async fn watch_auto(
    app: AppHandle,
    state: SharedState<'_>,
    open: bool,
) -> Result<EngineView, String> {
    blocking(&state, move |core| {
        let r = core.watch_auto(open);
        draw(&app, &core);
        r.map(|_| core.engine_view())
    })
    .await
}

/// Go live (`true`) or back to off; `keep_watching` keeps a dry-run engine
/// running for the Auto view.
#[tauri::command]
async fn set_auto_switch(
    app: AppHandle,
    state: SharedState<'_>,
    enabled: bool,
    keep_watching: bool,
) -> Result<EngineView, String> {
    blocking(&state, move |core| {
        let r = core.set_auto_switch(enabled, keep_watching);
        changed(&app, &core);
        r.map(|_| core.engine_view())
    })
    .await
}

/// Hide the dashboard to the tray (the header's Hide button, Esc, Cmd/Ctrl+W).
#[tauri::command]
fn hide_window(app: AppHandle) {
    hide(&app);
}

/// `install`, `uninstall`, `start`, `stop` or `restart` the background
/// service; the message to show.
#[tauri::command]
async fn service_action(
    app: AppHandle,
    state: SharedState<'_>,
    action: String,
) -> Result<String, String> {
    let action = match action.as_str() {
        "install" => Action::ServiceInstall,
        "uninstall" => Action::ServiceUninstall,
        "start" => Action::ServiceStart,
        "stop" => Action::ServiceStop,
        "restart" => Action::ServiceRestart,
        other => return Err(format!("unknown service action: {other}")),
    };
    blocking(&state, move |core| {
        let r = core.service_action(&action);
        let _ = app.emit("engine", core.engine_view());
        changed(&app, &core);
        r
    })
    .await
}

#[tauri::command]
fn update_status(app: AppHandle) -> UpdateView {
    update_view(&app)
}

/// Check for a newer release now; the view after the check.
#[tauri::command]
async fn check_update(app: AppHandle, state: SharedState<'_>) -> Result<UpdateView, String> {
    blocking(&state, move |core| Ok(check_for_updates(&app, &core, true))).await
}

/// Install the update on offer and relaunch.
#[tauri::command]
async fn install_update(app: AppHandle, state: SharedState<'_>) -> Result<(), String> {
    blocking(&state, move |core| install_update_now(&app, &core)).await
}

/// One dry-run engine tick; its log entries.
#[tauri::command]
async fn check_once(state: SharedState<'_>) -> Result<Vec<LogEntry>, String> {
    blocking(&state, |core| Ok(core.check_once())).await
}
