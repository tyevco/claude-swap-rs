# Troubleshooting and FAQ

## Do I need to restart Claude Code after a switch?

Usually not. On Linux and Windows the credential is a file Claude Code re-reads when it changes,
so the next message uses the new account. On macOS it lives in the Keychain, which Claude Code
caches for about 30 seconds, so a running session picks the switch up shortly after. Restart
Claude Code (or reopen the VS Code extension tab) to apply it at once.

## Keychain prompts

On macOS, cswap creates and reads Keychain items through `/usr/bin/security`, the same tool Claude
Code uses, never through its own binary. An item's access list then names `security`, which does
not change when cswap is upgraded, so there is normally no "wants to use your keychain" prompt.

- If macOS does ask about `security` (an item created some other way, or a Keychain policy),
  choose **Always Allow**; **Allow** asks again next time.
- If the login Keychain is locked, or `security` does not answer in time, reads fail rather than
  being mistaken for "no credential". The tray app says "Couldn't read the active credential: the
  Keychain didn't answer"; unlock the Keychain (Keychain Access ▸ File ▸ Unlock) and try again.
  `cswap add` in a terminal shows the full error.

## The menu bar icon is missing (macOS)

macOS hides menu bar items that do not fit, and on a MacBook with a notch the space left of the
notch fills quickly. The app is running if `cswap tui` opens its dashboard.

- Quit menu bar items you do not need, or shorten the title: Settings in the app controls what
  the title shows (account name, percentages, per-model figures).
- Use a menu bar manager such as [Ice](https://github.com/jordanbaird/Ice) (free) or
  [Bartender](https://www.macbartender.com) to move cswap into the always-visible section.
- Hold ⌘ and drag the icon to the right, nearer the clock, so it is hidden last.

## The tray icon is missing (Linux)

GNOME has no tray of its own. Install and enable the
[AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/)
extension (Ubuntu's default session already has it), then log out and in. KDE Plasma, Xfce,
Cinnamon and MATE show the icon natively. On a tiling window manager, your bar needs a tray. See
[the tray icon](../install/linux-debian.md#the-tray-icon).

## Unsigned app warnings

Neither the CLI nor the tray app is code-signed or notarized yet.

| Platform | What you see | What to do |
|---|---|---|
| macOS, CLI | "cswap cannot be opened because the developer cannot be verified" | Only for browser downloads: `xattr -d com.apple.quarantine /path/to/cswap` |
| macOS, app | "cswap.app cannot be opened" | System Settings ▸ Privacy & Security ▸ **Open Anyway** (right-click ▸ **Open** on macOS 14 and older), or `xattr -dr com.apple.quarantine /Applications/cswap.app` |
| Windows | "Windows protected your PC" (SmartScreen), for the installer or the zip's `cswap.exe` | **More info ▸ Run anyway** |

Check downloads against `SHA256SUMS` from the same release first. `cswap upgrade` refuses a binary
whose checksum does not match.

## Moving from the Python claude-swap

The Rust version reads and writes the **same data**: the same backup root, `sequence.json`,
Keychain items, `settings.json` and `--json` output. There is nothing to migrate.

- Both can be installed side by side while you try it. They share the same file locks, so they
  never write at the same time. Put the one you want first on `PATH`.
- The Textual TUI (`cswap tui`, `cswap watch`) and the macOS menu bar (`cswap menubar`) are
  replaced by the [tray app](../use/tray.md); those commands open it. Its first launch copies the
  menu bar's settings (`menubar_settings.json`) and leaves the old file in place.
- The menu bar's own LaunchAgent is replaced by the app's **Start at login** setting, and
  background auto-switch by [`cswap service install`](../use/service.md). Remove the old menu bar
  agent with the Python version (`cswap menubar --uninstall-service`) before installing the new
  service, so two engines do not run.
- New here: [fallback accounts](../guide/fallback-accounts.md) (`cswap fallback`). The Python
  version ignores the mark, so an account marked fallback is an ordinary account to it.

## Where are the logs?

| What | Where |
|---|---|
| CLI and tray app | `claude-swap.log` in the backup root |
| Background service | macOS `~/Library/Logs/cswap-auto.log`; elsewhere `cswap-auto.log` in the backup root |

The tray app's Help ▸ **Open log file** opens the first.
