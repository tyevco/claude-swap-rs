# The tray app

`apps/tray` is a Tauri v2 tray app with a dashboard window, for macOS, Windows and Linux.
It replaces the Python version's macOS menu bar (`cswap menubar`) and its terminal
dashboard (`cswap tui`, `cswap watch`). All account logic is `cswap-core`'s; the app
formats what the core reports and hosts its auto-switch engine.

## Running it

From `apps/tray` (Node 24 and pnpm):

```sh
pnpm install
pnpm tauri dev      # dev build against the Vite dev server
pnpm tauri build    # release bundle (.app/.dmg, .msi, .deb/.AppImage)
```

`pnpm build` type-checks and builds the frontend alone. The Rust side builds with the
rest of the workspace (`cargo test --all`); on Linux it needs WebKitGTK 4.1 and the
app indicator library (see `.github/workflows/ci.yml`).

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

## The tray

The title shows the active account's alias (or the first 12 characters of its email),
its 5h and 7d figures, the first shown window's reset countdown and, optionally, its
per-model figures. `?` stands for a window whose reset has passed, `rejected (!)` for a
refused setup-token probe, and `⚠` for auto-switch enabled but not running. macOS draws
the title beside the icon; Windows and Linux show it as the tooltip.

The menu matches the Python menu bar, plus a **Fallback account** submenu and a
`(fallback)` marker on account rows. Removing an account and adding one from a setup
token open the dashboard, which asks for confirmation and the token.

Notifications: a manual switch, an automatic switch, entering or leaving a fallback
account (by any route), a quarantined account, all accounts exhausted, a configuration
warning, an engine error (once per distinct message per hour), and the engine stopping.

## Auto-switch

With **Auto-switch accounts** on, the app runs the core engine live on a worker thread,
the same engine as `cswap auto`, with the same rules ([auto-switch.md](auto-switch.md)).
It shares `autoswitch_state.json` and its lock with any `cswap auto` on the machine.
The on/off choice is kept across restarts. If the engine stops, the menu's first row
says so and restarts it on a click.

With auto-switch off, the dashboard's Auto view runs the engine in dry-run while it is
open: it shows what would happen and switches nothing until **Go live**, which turns
auto-switch on.

Threshold, weekly threshold, strategy and model limits are the core `autoswitch.*`
settings (`cswap config`); changing one restarts a running engine.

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
