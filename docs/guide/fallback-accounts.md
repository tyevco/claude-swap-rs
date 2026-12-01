# Fallback accounts

A **fallback account** is one kept for when the rest are out of quota: a personal account beside
team seats, or an Enterprise seat you would rather not spend. Auto-switch treats it as a last
resort and leaves it as soon as a primary account has room again.

```sh
cswap fallback 3            # mark account 3 as a fallback
cswap fallback              # list fallback accounts
cswap fallback 3 --unset    # back into the primary rotation
```

Here accounts 1 and 2 are both over the 90% line, account 3 is a fallback and account 4 is
disabled, so the only target left is the fallback account:

```text
$ cswap list
Accounts:
  1: alice (alice@example.com) (active) · Team
     ├ 5h:     96%   resets 19:42         in 1h 39m
     ├ 7d:     58%   resets Dec 3 23:02   in 3d 4h
     └ Fable:  41%   resets Dec 3 23:02   in 3d 4h

  2: bob (bob@example.com) · Team
     ├ 5h:     95%   resets 19:42         in 1h 39m
     ├ 7d:     71%   resets Dec 3 23:02   in 3d 4h  (ahead of pace)
     └ Fable:  64%   resets Dec 3 23:02   in 3d 4h

  3: corp (corp@example.com) (fallback) · Enterprise
     ├ 5h:   8%   resets 19:42         in 1h 39m
     └ 7d:  22%   resets Dec 3 23:02   in 3d 4h

  4: dana (dana@example.com) (disabled) · Pro
     ├ 5h:  15%   resets 19:42         in 1h 39m
     └ 7d:  35%   resets Dec 3 23:02   in 3d 4h
```

```text
$ cswap fallback
Fallback accounts (used only when no other account has headroom):
  Account-1  alice@example.com  primary
  Account-2  bob@example.com  primary
  Account-3  corp@example.com  fallback
  Account-4  dana@example.com  primary
Read by: cswap auto and cswap switch
```

```text
$ cswap auto --once --dry-run
18:02:39  Account-1 (alice@example.com): 5h 96% used (switch at 90%) | others: #2: 5h 95% · 7d 71%, #3: 5h 8% · 7d 22%, #4: 5h 15% · 7d 35%
18:02:39  [dry-run] would switch Account-1 -> Account-3 (corp@example.com) (proactive)
```

- It is chosen only when a move is **forced** (the active account is over its lines, at its limit
  or unreadable) and no primary account qualifies.
- While it is active, each check looks for a primary account with room; the move back is reported
  as `fallback-return`, and staying is reported as `staying-on-fallback`. How much room a primary
  needs is `autoswitch.fallbackReturnPct` (below).
- An explicit `cswap switch 3` can always name it.
- It shows as `(fallback)` in `cswap list` and the tray menu, and `"fallback": true` in `--json`.

## Coming back sooner or later

A primary account takes over again once it has at least the hysteresis margin (10 points by
default) of room under each of its own lines. `autoswitch.fallbackReturnPct` sets that room for
the return alone:

```sh
cswap config set autoswitch.fallbackReturnPct 0    # any primary below its lines
cswap config set autoswitch.fallbackReturnPct 25   # wait until a primary has 25 points of room
cswap config unset autoswitch.fallbackReturnPct    # back to the hysteresis margin
```

`0` leaves the fallback account as soon as a primary is below its lines at all, which spends the
least fallback quota but may come back to the fallback soon after. A larger value stays longer
and moves back to a primary with room to work.

## How much time on fallback

Every switch that lands, from `cswap switch`, the dashboard or auto-switch, is recorded with its
trigger in `switch_history.jsonl` in the backup root (the last 2,000 switches).
`cswap fallback --report` reads it:

```text
$ cswap fallback --report
Fallback usage:
  Now:          on Account-3 (corp@example.com) for 1h 12m
  Today:        1h 12m
  Last 7 days:  3h 5m in 2 entries
  Recorded:     3h 5m in 2 entries
  Last entry:   16:50  Account-1 -> Account-3 (corp@example.com)  proactive
                #1 5h 96% (line 90%), #2 5h 95% (line 90%)
```

- Time counts from a switch onto a fallback account until the next switch onto a primary one.
  Leaving it outside cswap (a `/login` in Claude Code) is not recorded, so a stint that ends that
  way is not counted.
- The last entry names its trigger, and for an auto-switch move the primary accounts' fullest
  window against its line at that moment.
- `--reset` starts the since-reset totals now (the `Recorded` line becomes `Since <date>`);
  today and the last 7 days are unaffected.
- `--json` prints the same figures ([JSON output](../reference/json-output.md)). `cswap status
  --json` and `cswap list --json` carry a short `fallback` summary, and the
  [dashboard](../use/tray.md)'s Overview shows a card such as
  "On fallback for 1h 12m (corp) — 3h this week" while an account is marked fallback.

The exact rules (cooldown, slow polling while idle, how it ranks against API-key accounts) are in
[Auto-switch rules: Fallback accounts](../reference/auto-switch.md#fallback-accounts).
