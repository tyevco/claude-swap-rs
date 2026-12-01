# CLI reference

`cswap` (or its alias `claude-swap`) does everything; the [tray app](tray.md) and the
[background service](service.md) are built on the same core. The help text below is the real
output of `cswap --help` and `cswap <command> --help`.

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

## Accounts

| Command | Does |
|---|---|
| `cswap list` (`ls`) | List accounts with their usage; `--json` for scripts, `--token-status` for token diagnostics |
| `cswap status` | Show the active account |
| `cswap current [--json] [--field F]` | Print the active account for scripts (see [Scripting](#scripting-which-account-is-active)) |
| `cswap add [--slot N] [--alias NAME]` | Add the account Claude Code is signed in as |
| `cswap login [--email E] [--sso] [--browser]` | Sign in to another account and add it; the active one stays |
| `cswap login <num\|email>` | Sign in again as a stored account (for a dead token) |
| `cswap add-token [TOKEN\|-]` | Register a setup token or API key |
| `cswap remove <num\|email>` (`rm`) | Remove an account |
| `cswap alias <num\|email> <name>` | A short name usable anywhere a number or email is |
| `cswap swap <a> <b>`, `cswap move <a> <slot>` | Renumber slots |

## Switching

| Command | Does |
|---|---|
| `cswap switch` | Rotate to the next account |
| `cswap switch <num\|email\|alias>` | Switch to one account |
| `cswap switch --strategy best` | Jump to the account with the most quota left |
| `cswap switch --strategy next-available` | Rotate, skipping accounts at their limit |

## Automatic switching

`cswap auto` runs the auto-switch engine in the foreground; [Auto-switch rules](../reference/auto-switch.md)
has every rule. To run it from login, use [`cswap service install`](service.md).

A single dry-run check shows what it would do and changes nothing:

```text
$ cswap auto --once --dry-run
18:02:39  Account-1 (alice@example.com): 5h 96% used (switch at 90%) | others: #2: 5h 95% · 7d 71%, #3: 5h 8% · 7d 22%, #4: 5h 15% · 7d 35%
18:02:39  [dry-run] would switch Account-1 -> Account-3 (corp@example.com) (proactive)
```

::: details cswap auto --help
```text
usage: cswap auto [-h] [--once] [--json] [--interval SECONDS]
                  [--threshold PCT] [--weekly-threshold PCT]
                  [--cooldown SECONDS] [--model NAMES]
                  [--include-api-key-accounts | --no-include-api-key-accounts]
                  [--strategy {best,weekly-first,consume-first,priority-consume-first}]
                  [--dry-run] [--debug]

Automatically switch accounts when the active one nears its 5h/7d rate limit. Runs a foreground polling loop; use --once for a single tick (cron-friendly).

options:
  -h, --help            show this help message and exit
  --once                Evaluate once, maybe switch, and exit (exit code =
                        outcome)
  --json                Emit one machine-readable JSON event per line on
                        stdout
  --interval SECONDS    Poll interval in loop mode (min 15; default 60)
  --threshold PCT       Switch when the active account's 5h window (or any
                        window, without a weekly line) reaches this
                        utilization (40-99.9; default 90)
  --weekly-threshold PCT
                        Separate switch line for the 7-day and per-model
                        weekly windows (50-99.9; default: the threshold). A
                        flag cannot unset a configured value; use 'cswap
                        config unset'
  --cooldown SECONDS    Minimum time between proactive switches (default 300)
  --model NAMES         Also switch when a per-model weekly limit is hit, not
                        just the account-wide 5h/7d windows. One name or a
                        comma-separated list (e.g. Fable, Opus, Sonnet, Haiku,
                        or 'Fable,Opus'), or 'all' for every per-model window
                        an account reports
  --include-api-key-accounts, --no-include-api-key-accounts
                        Allow switching onto managed API-key accounts as a
                        last resort (they bill per token; default: excluded)
  --strategy {best,weekly-first,consume-first,priority-consume-first}
                        Target selection: 'best' (most quota left; default),
                        'weekly-first' (switch at the threshold like best,
                        onto the account whose weekly window resets soonest),
                        'consume-first' (proactively use the account whose
                        weekly window resets soonest), or 'priority-consume-
                        first' (highest account priority, then soonest weekly
                        reset; only targets below all switch lines)
  --dry-run             Evaluate and report, but never switch or write state
  --debug               Enable debug logging

Exit codes with --once:
  0  switched to another account
  1  error (network trouble, lock contention, ...)
  2  no action needed
  3  blocked: wanted to switch but no viable target / all exhausted

Examples:
  cswap auto                       # foreground loop, switch at 90% used
  cswap auto --threshold 80        # switch earlier
  cswap auto --weekly-threshold 97 # let the weekly window run higher before switching
  cswap auto --model Fable         # also switch when the Fable weekly limit is hit
  cswap auto --json                # one JSON event per line (for scripts)
  cswap auto --once; echo $?       # single tick, outcome in exit code
  cswap auto --dry-run             # log decisions, never actually switch

Defaults live in settings.json in the backup root; flags override them.

```
:::

Per-account policy for auto-switch:

| Command | Does |
|---|---|
| `cswap disable N` / `cswap enable N` | Hold an account out of rotation, or put it back |
| `cswap fallback N [--unset]` | Mark a [fallback account](../guide/fallback-accounts.md); bare `cswap fallback` lists them |
| `cswap fallback --report [--reset] [--json]` | Time spent on fallback accounts and why ([report](../guide/fallback-accounts.md#how-much-time-on-fallback)) |
| `cswap threshold N PCT [--unset]` | One account's own switch-away line (40 to 99.9) |
| `cswap priority N TIER [--unset]` | Tier for `priority-consume-first` (0 to 1000) |

## Scripting: which account is active

`cswap current` prints the account Claude Code is signed in as, one line, for a shell prompt or
a script:

```text
$ cswap current
2 bob@example.com (bob)
$ cswap current --field email
bob@example.com
$ cswap current --json
{
  "schemaVersion": 1,
  "number": 2,
  "email": "bob@example.com",
  "alias": "bob",
  "organizationName": "",
  "organizationUuid": "",
  "fallback": false,
  "managed": true
}
```

- `--field number|email|alias|org|org-uuid` prints that value alone (an empty line when the
  account has none, such as an alias).
- A login cswap does not manage prints its email alone, and `"managed": false` with `"number":
  null` in `--json`. It still exits `0`.
- With no login at all it exits `1`; with `--json` it prints the
  [error envelope](../reference/json-output.md#the-contract) (`NoActiveAccountError`).
- It reads cswap's account list (`sequence.json`) and Claude Code's config, and nothing else: it
  never makes a network request and never takes cswap's or Claude Code's locks, so a prompt can
  run it on every line even while a switch is in progress.

`cswap status --json` carries the same identity beside the active account's usage, but it may
read usage over the network first:

```sh
cswap status --json | jq -r .active.email   # may fetch usage
cswap current --field email                 # never fetches
cswap current --json | jq -r '.alias // .email'
```

## Background service

::: details cswap service --help
```text
usage: cswap service [-h] [--json] [--debug]
                     [{install,uninstall,start,stop,restart,status}]

Run auto-switch (cswap auto) as a background service that starts at login: a
LaunchAgent on macOS, a systemd user unit on Linux, a scheduled task at logon
on Windows. No root or admin rights are needed. With no action, shows its
status.

positional arguments:
  {install,uninstall,start,stop,restart,status}
               install: register it for this cswap and start it now;
               uninstall: stop it and remove it; start, stop, restart: for
               this session (a stopped service starts again at login);
               status: installed? running? which cswap does it run?

options:
  -h, --help   show this help message and exit
  --json       Emit machine-readable JSON to stdout
  --debug      Enable debug logging

Examples:
  cswap service install       # start now and at every login
  cswap service status        # pid, executable, log file
  cswap service stop          # pause until the next login
  cswap service uninstall

The service runs `cswap auto --json` and shares settings.json with it. The tray
app shows its status and decisions and never runs a second engine beside it.
After `cswap upgrade` an installed service is restarted onto the new build.
```
:::

## Session mode

`cswap run` launches Claude Code as an account in this terminal only; see
[Session mode](../guide/session-mode.md). `cswap map` and `cswap unmap` tie directories to accounts.

## Configuration

Settings live in `settings.json` in the backup root. `cswap config` lists them; flags on
`cswap auto` override them for one run.

::: details cswap config --help
```text
usage: cswap config [-h] [--json] [--debug] {list,get,set,unset,path} ...

Read and edit claude-swap settings (settings.json in the backup root).

positional arguments:
  {list,get,set,unset,path}
    list                Show all effective settings (the default)
    get                 Print one setting's effective value
    set                 Validate and persist one setting
    unset               Remove one setting (revert to the default)
    path                Print the file `set` writes (settings.json, or
                        settings.local.json once it exists)

options:
  -h, --help            show this help message and exit
  --json                Emit machine-readable JSON to stdout (with list or
                        get)
  --debug               Enable debug logging

Keys:
  autoswitch.threshold              Switch when the 5h window (or any window, if no weekly line) reaches this pct (default 90)
  autoswitch.weeklyThreshold        Switch line for the 7d and per-model windows (unset: threshold) (default (none))
  autoswitch.intervalSeconds        Poll interval for the cswap auto loop, in seconds (default 60)
  autoswitch.cooldownSeconds        Minimum seconds between proactive switches (default 300)
  autoswitch.hysteresisPct          A target must beat the active account by this many pct of headroom (default 10)
  autoswitch.strategy               How auto-switch picks the target account (default best)
  autoswitch.includeApiKeyAccounts  Allow rotating onto managed API-key accounts (bill per token) (default false)
  autoswitch.unhealthyTicks         Consecutive failed polls before an account is unhealthy (default 3)
  autoswitch.model                  Also switch on these models' weekly limits (e.g. Fable, Fable,Opus, or all) (default (none))
  autoswitch.fallbackReturnPct      Room a primary needs under its lines to leave a fallback account (unset: hysteresisPct) (default (none))
  ui.theme                          Color theme; auto follows the terminal background (default auto)
  ui.orgTag                         Show the [org] tag beside accounts; auto only where accounts share an email (default auto)
  run.shareHistory                  cswap run shares one chat history across accounts (default true)
  updates.check                     Check PyPI once a day and print a hint when a newer release exists (default true)
  usage.headerProbe                 Read setup-token usage from a 1-token Haiku request's rate-limit headers (opt-in: uses quota) (default false)
  usage.fableProbe                  With usage.headerProbe, also read Fable's weekly limit from a 1-token Fable request (opt-in: uses Fable quota) (default false)
  usage.requestLog                  Log one line per usage request (slot, token tag, request id, cf-ray) to trace a 429 (opt-in) (default false)

Examples:
  cswap config                              # list effective settings
  cswap config get autoswitch.threshold
  cswap config set autoswitch.threshold 80
  cswap config set autoswitch.weeklyThreshold 97  # own line for the 7d/per-model windows
  cswap config unset autoswitch.threshold   # back to the default
  cswap config path                         # the file `set` writes

```
:::

## Moving accounts between machines

| Command | Does |
|---|---|
| `cswap export <path> [--account N] [--full]` | Export accounts (credentials and the `oauthAccount` config) |
| `cswap import <path> [--force]` | Import them; `--force` replaces existing accounts |
| `cswap import-usage <path> [--hold SECONDS]` | Adopt another machine's `cswap list --json` usage readings |
| `cswap unclaimed [--purge ID]` | List or drop stashed credential entries |

## Dashboards and maintenance

| Command | Does |
|---|---|
| `cswap tui` (also bare `cswap`) | Open the [tray app](tray.md)'s dashboard |
| `cswap watch` | Open the dashboard on its Watch view |
| `cswap menubar` | Start the tray app in the tray only |
| `cswap upgrade` (`update`) | Replace this install with the latest release, or `brew upgrade` |
| `cswap purge` | Remove all claude-swap data |

`cswap tui`, `watch` and `menubar` start `cswap-tray` from beside `cswap`, or on macOS the
installed `cswap.app`; they report that the app is not installed otherwise. The help text below
still describes `menubar`'s old service flags, which now point you at `cswap service` and the
app's **Start at login** setting.

## Full help

::: details cswap --help
```text
usage: cswap <command> [args] [options]

Multi-Account Switcher for Claude Code

Commands:
  cswap help                       show this help
  cswap list                       list managed accounts
  cswap status                     show current account
  cswap current [--field F]        print the active account (for scripts)
  cswap switch                     rotate to the next account
  cswap switch <num|email>         switch to a specific account
  cswap add                        add the account Claude Code is signed in as
  cswap login                      sign in to another account and add it; the active one stays
  cswap login <num|email>          sign in again as a stored account
  cswap add-token [TOKEN|-]        register a setup-token or API key
  cswap remove <num|email>         remove an account
  cswap disable <num|email>        hold an account out of auto-rotation
  cswap enable <num|email>         return a disabled account to rotation
  cswap threshold <num|email> <pct>  set one account's switch-away point
  cswap threshold <num|email> --unset  clear it (use the global default)
  cswap threshold                  list the global default and overrides
  cswap priority <num|email> <tier>  set priority (higher first; default 0)
  cswap priority                   list account priorities
  cswap fallback [num|email]       mark a fallback account (bare: list; --unset clears)
  cswap fallback --report          time spent on fallback accounts, and why
  cswap run <num|email> [-- ...]   run as an account, this terminal only
  cswap run                        run the current dir's mapped account
  cswap map <num|email> [path]     map a directory to an account
  cswap map                        list directory mappings
  cswap unmap [path]               remove a directory mapping
  cswap alias <num|email> <name>   set a short alias for an account
  cswap alias <num|email> --unset  remove an account's alias
  cswap alias                      list all aliases
  cswap swap <a> <b>               exchange two accounts' slot numbers
  cswap move <a> <slot>            assign an account to a slot (swaps if taken)
  cswap auto                       auto-switch when nearing rate limits
  cswap service install            run auto-switch in the background, from login
  cswap service status             is the background service running?
  cswap config [set KEY VALUE]     show or change settings (settings.json)
  cswap unclaimed [--purge ID]     list or drop stashed credential entries
  cswap export <path>              export accounts
  cswap import <path>              import accounts
  cswap import-usage <path>        adopt usage another machine read (list --json)
  cswap tui                        interactive dashboard (also: bare cswap)
  cswap watch                      dashboard, opened on the live watch page
  cswap menubar                    macOS menu bar app, kept running by launchd
  cswap menubar --service-status   is it running? does it start at login?
  cswap upgrade                    self-upgrade to latest
  cswap purge                      remove all claude-swap data

Aliases: ls=list  rm=remove  update=upgrade

options:
  -h, --help            show this help message and exit
  --version             show program's version number and exit
  --debug               Enable debug logging
  --token-status        Show source-labelled OAuth token diagnostics (use with
                        'list')
  --json                Emit machine-readable JSON to stdout (use with 'list',
                        'status', or 'switch'). See README 'JSON output for
                        scripting'.
  --strategy {best,next-available}
                        With bare 'switch': pick the target by remaining 5h/7d
                        quota. 'best' jumps to the account with the most
                        headroom; 'next-available' rotates to the next
                        account, skipping any at their limit
  --model NAMES         With 'switch --strategy': also count these models'
                        per-model weekly limits when comparing accounts
                        (comma-separated display names, or 'all'). Defaults to
                        the autoswitch.model setting
  --slot NUM            Specify slot number when adding account (use with
                        'add' or 'add-token')
  --email EMAIL         Email address for the account. Optional with 'add-
                        token'; defaults to setup-token-{slot}@token.local (or
                        api-key-{slot}@token.local for API keys) since these
                        tokens carry no real email metadata. With 'login', the
                        address to pre-fill on the sign-in page.
  --sso                 Ask Claude Code for an SSO sign-in (use with 'login')
  --browser             Let Claude Code open the sign-in in your default
                        browser, which signs in the account that browser
                        already holds, instead of printing a link to open
                        yourself (use with 'login')
  --account NUM|EMAIL   Limit export to one account (use with 'export')
  --alias NAME          Set a short display alias for the account (use with
                        'add' or 'login')
  --force               Overwrite existing accounts during import; with
                        'switch <num|email>', activate the stored credentials
                        without backing up the current login first
  --full                Include full ~/.claude.json in export (default:
                        oauthAccount only)
  --hold SECONDS        With 'import-usage': keep this machine from fetching
                        the imported accounts for this many seconds (0 lifts
                        an earlier hold)
  --install-service     With 'menubar': register the menu bar to start at
                        login and (re)start it now; plain 'cswap menubar' does
                        this on first use (macOS)
  --uninstall-service   With 'menubar': stop the menu bar and remove its
                        LaunchAgent (macOS)
  --service-status      With 'menubar': report whether the menu bar service is
                        installed, running and set to start at login
  --foreground          With 'menubar': run the menu bar attached to this
                        terminal instead of as the background service
  --auto-switch         With 'menubar' or 'menubar --install-service': turn
                        the menu bar's auto-switch on (it defaults to off)
  --no-auto-switch      With 'menubar' or 'menubar --install-service': turn
                        the menu bar's auto-switch off

Flags combine with subcommands:
  cswap switch --strategy best           # pick the account with most quota left
  cswap switch --strategy next-available # rotate, skipping rate-limited accounts
  cswap switch user@example.com
  cswap list --token-status
  cswap list --json
  cswap import-usage usage.json --hold 600  # adopt another machine's list --json
  cswap add --slot 3                      # add to a specific slot
  cswap login --email me@example.com      # pre-fill the address on the sign-in page
  cswap login 2 --browser                 # the default browser already holds account 2
  cswap add-token sk-ant-oat01-... --email me@example.com
  cswap run 2 -- --resume                 # forward args after '--' to claude
  cswap auto --once                       # single auto-switch tick (cron-friendly)
  cswap config set autoswitch.threshold 80

The original flag spellings (cswap --switch, cswap --list, ...) keep working.

```
:::
