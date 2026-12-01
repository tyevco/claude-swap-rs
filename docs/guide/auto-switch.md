# Auto-switch

`cswap auto` watches the active account's usage windows (the 5-hour window, the 7-day window and,
if you ask, per-model weekly windows) and switches before one runs out.

```sh
cswap auto                        # foreground loop, switch at 90% used
cswap auto --threshold 80         # switch earlier
cswap auto --weekly-threshold 97  # let the weekly window run higher
cswap auto --once --dry-run       # one check, report what it would do
```

Three places can host the same engine, and only one runs at a time:

| Host | When to use it |
|---|---|
| `cswap auto` in a terminal | Trying it out; cron with `--once` |
| The [background service](../use/service.md) (`cswap service install`) | Always on from login, no window |
| The [tray app](../use/tray.md) (**Auto-switch accounts**) | You keep the app running anyway |

Pick a **strategy** with `--strategy` or `cswap config set autoswitch.strategy`: `best` (default,
most quota left), `weekly-first`, `consume-first` (spend weekly quota that would otherwise expire)
or `priority-consume-first` (your own ranking). Every rule, threshold and exit code is in
[Auto-switch rules](../reference/auto-switch.md).
