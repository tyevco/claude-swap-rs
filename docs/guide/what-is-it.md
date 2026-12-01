# What it is

cswap switches [Claude Code](https://claude.com/claude-code) between several accounts. Claude
Code holds one login at a time; cswap keeps a copy of each account's login and puts the one you
want in place, so a switch takes a second and needs no browser.

On top of switching by hand it can:

- **switch automatically** before the active account hits its 5-hour or weekly limit
  ([Auto-switch](auto-switch.md));
- keep **fallback accounts** that are used only when every other account is out of quota
  ([Fallback accounts](fallback-accounts.md));
- run Claude Code as another account **in one terminal only** ([Session mode](session-mode.md));
- show every account's usage in a **tray app and dashboard** ([Tray app](../use/tray.md)), and run
  auto-switch as a **background service** from login ([Background service](../use/service.md)).

## Two binaries, one optional app

| Piece | What it is |
|---|---|
| `cswap` (and its alias `claude-swap`) | The command line. Everything works from here. |
| `cswap-tray` | The tray app and dashboard (Tauri). Optional; installers on each release, which also carry `cswap`. |

## The Rust and Python versions

This is a rewrite of the Python [claude-swap](https://github.com/tyevco/claude-swap). It uses the
same backup root, `sequence.json`, Keychain items and `--json` output, so both versions see the
same accounts. See [Moving from the Python claude-swap](../reference/troubleshooting.md#moving-from-the-python-claude-swap).
