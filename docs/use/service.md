# The background service

`cswap service` runs auto-switch (`cswap auto`) as a per-user background service: it
starts at login, restarts after a crash, and needs no terminal or tray app. No root or
admin rights are needed. How it is built lives in the `cswap_core::service` doc comment.

## Commands

```sh
cswap service install     # register it for this cswap and start it now
cswap service status      # installed? running? pid, executable, log
cswap service stop        # stop until the next login
cswap service start
cswap service restart     # after `cswap config set autoswitch.*`
cswap service uninstall   # stop it and remove it
```

```text
$ cswap service status
Background service (launchd: io.github.tyevco.cswap.auto)
  Not installed. `cswap service install` runs auto-switch at every login.
```

Every action takes `--json` (`status --json` prints the status object; the actions print
`{"schemaVersion", "action", "status"}`).

| Platform | What `install` registers | Log |
|---|---|---|
| macOS | LaunchAgent `~/Library/LaunchAgents/io.github.tyevco.cswap.auto.plist` (`launchctl bootstrap gui/<uid>`) | `~/Library/Logs/cswap-auto.log` |
| Linux, WSL | systemd user unit `~/.config/systemd/user/cswap-auto.service` (`systemctl --user enable`) | `cswap-auto.log` in the backup root |
| Windows | scheduled task `cswap-auto` at logon, run hidden through `conhost.exe --headless` | `cswap-auto.log` in the backup root |

The log holds `cswap auto --json` events, one per line, and is rotated to `.log.1` past
5 MiB when the service is (re)started from cswap.

## What to know

- `install` pins the running `cswap` (a `PATH` symlink such as Homebrew's is kept, not
  resolved) and the shell's `CLAUDE_CONFIG_DIR`, `CLAUDE_SECURESTORAGE_CONFIG_DIR`,
  `XDG_DATA_HOME` and proxy variables. Run it again from another profile or install to
  re-point it; `status` warns when the pinned executable is gone or is not this one.
- `cswap upgrade` restarts a running service onto the new build, and re-points it when the
  pinned executable moved.
- The engine reads its settings at start. The tray app restarts the service when you
  change a setting there; after `cswap config set autoswitch.*` run
  `cswap service restart`.
- The tray app shows the service's status and decisions, notifies its switches, and
  never runs its own engine while the service is installed ([tray app](tray.md)).
- On Linux a user systemd must be running (`systemctl --user`); WSL needs systemd
  enabled. Without it `install` writes the unit and says how to enable it. A user unit runs
  while you are logged in; for a machine with no session open, see
  [lingering](../install/linux-generic.md#_3-run-auto-switch-in-the-background-optional).
