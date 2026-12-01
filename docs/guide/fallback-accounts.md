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
  as `fallback-return`, and staying is reported as `staying-on-fallback`.
- An explicit `cswap switch 3` can always name it.
- It shows as `(fallback)` in `cswap list` and the tray menu, and `"fallback": true` in `--json`.

The exact rules (cooldown, slow polling while idle, how it ranks against API-key accounts) are in
[Auto-switch rules: Fallback accounts](../reference/auto-switch.md#fallback-accounts).
