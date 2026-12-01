# The tray app

`apps/tray` is a Tauri v2 tray app with a dashboard window, for macOS, Windows and Linux.
It replaces the Python version's macOS menu bar (`cswap menubar`) and its terminal
dashboard (`cswap tui`, `cswap watch`). All account logic is `cswap-core`'s; the app
formats what the core reports and hosts its auto-switch engine.

![The dashboard's Overview on macOS](/screenshots/macos-overview-light.png){.only-light}
![The dashboard's Overview on macOS](/screenshots/macos-overview-dark.png){.only-dark}

## Running it

Installing it: [macOS](../install/macos.md#_4-install-the-tray-app-optional),
[Windows](../install/windows.md#_4-install-the-tray-app-optional),
[Linux](../install/linux-debian.md#_4-install-the-tray-app-optional). For development, from
`apps/tray` (Node 24 and pnpm):

```sh
pnpm install
pnpm tauri dev      # dev build against the Vite dev server
pnpm tauri build    # release bundle (.app/.dmg, .msi, .deb/.AppImage)
```

The release workflow builds `cswap` for the target first, copies it to
`src-tauri/binaries/cswap-<target>`, and adds `--config src-tauri/tauri.release.conf.json`,
which bundles it beside `cswap-tray` as a Tauri sidecar (`externalBin`). That file is kept
out of `tauri.conf.json` because Tauri checks that a sidecar exists at every build.

`pnpm build` type-checks and builds the frontend alone. The Rust side builds with the
rest of the workspace (`cargo test --all`); on Linux it needs WebKitGTK 4.1 and the
app indicator library (see `.github/workflows/ci.yml`).

## The views

| View | Shows |
|---|---|
| Overview | The active account's card (usage windows, badges, its policy editor) and the other accounts |
| Switch | Every account; click one to switch, or **Switch to best**, **Next available**, **Rotate to next** |
| Watch | A grid of every account's card, hands-off until **Switch…** arms one pick |
| Auto | Who runs auto-switch, **Check now** (one dry-run tick), the next best account and the decision log |
| Settings | Appearance, tray title, the `autoswitch.*` settings, [updates](#updates) and switch history |

::: details Screenshots of each view
**Switch**

![Switch view](/screenshots/macos-switch-light.png){.only-light}
![Switch view](/screenshots/macos-switch-dark.png){.only-dark}

**Watch**

![Watch view](/screenshots/macos-watch-light.png){.only-light}
![Watch view](/screenshots/macos-watch-dark.png){.only-dark}

**Auto** (dry-run: with both team accounts over the line it would move to the fallback account)

![Auto view](/screenshots/macos-auto-light.png){.only-light}
![Auto view](/screenshots/macos-auto-dark.png){.only-dark}

**Settings**

![Settings view](/screenshots/macos-settings-light.png){.only-light}
![Settings view](/screenshots/macos-settings-dark.png){.only-dark}
:::

## Launch arguments

The app is single-instance. A second launch hands its arguments to the running one and
exits, so these also bring an open app's window forward.

| Argument | Opens |
|---|---|
| (none), `--tray`, `--autostart` | the tray only (a second launch with no argument opens the dashboard) |
| `--dashboard` | the dashboard's overview |
| `--switch` | the Switch view |
| `--watch` | the Watch view |
| `--auto` | the Auto view |

`cswap tui`, `cswap watch` and `cswap menubar` are meant to start the app with
`--dashboard`, `--watch` and `--tray`.

## The window

Closing the dashboard hides it to the tray (the menu bar on macOS); the app keeps running
until **Quit**. The header's **Hide to menu bar / tray** button, Esc (when no dialog is
open) and Cmd+W / Ctrl+W hide it too, and the tray menu's **Show dashboard** / **Hide
dashboard** toggles it. The native minimize button is kept.

On macOS the app is a menu-bar-only app (no Dock icon) while the dashboard is hidden.
Showing the dashboard makes it a regular app with a Dock icon and the menu bar's
application menus, and brings it to the front; hiding it goes back to menu-bar-only.

## The application menu

The dashboard has a desktop app's menus: in the macOS menu bar while it is shown, and as
the window's menu bar on Windows and Linux. They use the tray menu's actions and are
rebuilt when the accounts, settings or service state change.

| Menu | Items |
|---|---|
| cswap (macOS) | About cswap, Check for updates…, Settings… (⌘,), Hide (⌘H), Hide Others, Show All, Quit (⌘Q) |
| File (Windows, Linux) | Settings… (Ctrl+,), Quit (Ctrl+Q) |
| Edit | Undo, Redo, Cut, Copy, Paste, Select All (the OS's own, for text fields) |
| Accounts | Switch to ▸ (active checked, disabled and fallback marked), Rotate to next, Switch to best, Next available, Add account ▸, Fallback ▸, Disable / enable ▸, Remove… ▸, Refresh now (Cmd/Ctrl+R) |
| Auto-switch | Enabled, Strategy ▸, Run one check now (a dry-run tick, shown in the Auto view), Background service ▸ (status, Install, Uninstall, Start, Stop, Restart) |
| View | Overview, Switch, Watch, Auto, Settings (Cmd/Ctrl+1 to 5) |
| Window | Minimize (Cmd/Ctrl+M), Hide dashboard (Cmd/Ctrl+W), Bring All to Front |
| Help | cswap documentation (the repository), Open log file, Check for updates… (Windows, Linux) |

## The tray

The title shows the active account's alias (or the first 12 characters of its email),
its 5h and 7d figures, the first shown window's reset countdown and, optionally, its
per-model figures. `?` stands for a window whose reset has passed, `rejected (!)` for a
refused setup-token probe, and `⚠` for auto-switch enabled but not running. macOS draws
the title beside the icon; Windows and Linux show it as the tooltip.

The menu matches the Python menu bar, plus a **Fallback account** submenu and a
`(fallback)` marker on account rows. Removing an account and adding one from a setup
token open the dashboard, which asks for confirmation and the token.

The first row names who runs auto-switch: this app or the background service. Settings
has **Run auto-switch as a background service**. **Check for updates…** sits above **Quit**,
and becomes **Install cswap X and restart** while an update is on offer.

Notifications: a manual switch, an automatic switch, entering or leaving a fallback
account (by any route), a quarantined account, all accounts exhausted, a configuration
warning, an engine error (once per distinct message per hour), and the engine stopping.

## Auto-switch

With **Auto-switch accounts** on, the app runs the core engine live on a worker thread,
the same engine as `cswap auto`, with the same rules ([auto-switch rules](../reference/auto-switch.md)).
It shares `autoswitch_state.json` and its lock with any `cswap auto` on the machine.
The on/off choice is kept across restarts. If the engine stops, the menu's first row
says so and restarts it on a click.

With auto-switch off, the dashboard's Auto view runs the engine in dry-run while it is
open: it shows what would happen and switches nothing until **Go live**, which turns
auto-switch on.

Threshold, weekly threshold, strategy and model limits are the core `autoswitch.*`
settings (`cswap config`); changing one restarts a running engine (or the background
service).

### The background service

Auto-switch can instead run as a background service ([background service](service.md)), which
starts at login without the app. Turn it on with Settings ▸ **Run auto-switch as a
background service**, the application menu's Auto-switch ▸ Background service, or
`cswap service install`. While it is installed:

- The app never runs an engine of its own. If it finds the service running while its own
  engine runs (installed from a terminal, say), it stops its engine and says so.
- **Auto-switch accounts** starts and stops the service, and the first row offers to
  start it when it is stopped.
- The Auto view shows the service's status, pid, executable and log with Start, Stop,
  Restart and Uninstall, and its decision log is the service's (read from its JSON-lines
  log); no dry-run engine runs. **Check now** runs one dry-run tick either way.
- Notifications for automatic switches, quarantines, exhaustion and configuration
  warnings come from the service's log; the fallback entered and left notifications come
  from the snapshots as before.

The app checks the service every 5 seconds. Uninstalling it moves auto-switch back into
the app, on if it was on.

## Updates

The app updates itself from GitHub releases, and the `cswap` it carries with it. It checks
at launch and every 6 hours while Settings ▸ **Check for updates automatically** is on (the
default); a failed check is retried after 30 minutes and never shown. **Check for updates**
is also in Settings, the tray menu and the application menu.

When a newer release exists, a banner above every view offers **Install & restart** (or
**Later**, for this session), and the first time the app finds that version it sends one
notification. Installing downloads the release's update bundle, checks its signature
against the public key built into the app, installs it and relaunches:

| Installed from | What the update replaces |
|---|---|
| macOS `.dmg` or `.app.tar.gz` | `cswap.app`, where it is |
| Windows `-setup.exe` | The per-user install, through the new setup in passive mode |
| Windows `.msi` | The machine-wide install, through the new `.msi` (Windows asks for admin rights) |
| AppImage | The AppImage file you ran |
| `.deb` or `.rpm` | Nothing: the banner links to the release page, and the package manager installs the new package |

A development build (`pnpm tauri dev`, or a debug build) never checks on its own and does
not install. Only final releases are offered; a pre-release never is.

**The background service.** If the service runs the app's own `cswap` (installed from
the app's Settings), it is restarted on the new version once the updated app starts; on
Windows it is stopped while the installer replaces `cswap.exe`. If it runs another `cswap`
(the CLI in `~/.local/bin`, say), the update leaves it alone and Settings says so; update
that copy with `cswap upgrade`. A copy inside the app refuses `cswap upgrade` and points
here instead.

How releases are signed: [Releasing](../reference/releasing.md).

## Settings

The app's own preferences live in `tray_settings.json` under the backup root. The first
launch with no such file copies the Python menu bar's `menubar_settings.json` (account
name, title percentage, model limits, refresh interval, auto-switch on/off) and leaves
the old file in place. **Start at login** uses the OS login items (a LaunchAgent on
macOS, the registry on Windows, an XDG autostart entry on Linux), started with
`--autostart`.

**Sign in to another account…** opens a terminal running `cswap login`: through a
`login.command` file under the backup root on macOS, a new console on Windows, and the
first terminal emulator found on Linux. The `cswap` beside the app's executable is
preferred, then the one on `PATH`.
