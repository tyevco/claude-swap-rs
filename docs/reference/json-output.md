# JSON output

`--json` output is shared with the Python claude-swap, byte for byte, so scripts written against
either version work with both. The full field reference lives in the Python version's
[JSON output reference](https://github.com/tyevco/claude-swap/blob/main/docs/json-output.md);
this page lists what emits JSON and the contract, not the fields.

| Command | Prints |
|---|---|
| `cswap list --json`, `cswap status --json`, `cswap switch --json` | One JSON object on stdout; notices go to stderr |
| `cswap auto --json` | One JSON event per line (`poll`, `switch`, `no-switch`, ...); see [Auto-switch rules](auto-switch.md#cron-and-systemd-timers) |
| `cswap config list --json`, `cswap config get --json` | The effective settings |
| `cswap current --json` | The active account's identity, read without network or locks ([Scripting](../use/cli.md#scripting-which-account-is-active)) |
| `cswap fallback --report --json` | Time on fallback accounts ([Fallback accounts](../guide/fallback-accounts.md#how-much-time-on-fallback)) |
| `cswap service status --json` | The service's status object; the other actions print `{"schemaVersion", "action", "status"}` ([Background service](../use/service.md)) |

## The contract

- Every payload carries a `schemaVersion` (currently `1`).
- A handled error prints `{"schemaVersion":1,"error":{...}}` and exits non-zero.
- Fields are **added, never renamed or removed**. Scripts should ignore fields and event kinds
  they do not know.
- Fields this version adds: `"fallback": true` on [fallback accounts](../guide/fallback-accounts.md)'
  rows, beside `"disabled"`.

## Fields this version adds

These exist only in this version; the Python version does not print them.

`list --json` and `status --json` carry a top-level `fallback` object while at least one account
is marked fallback (absent otherwise):

```json
"fallback": {"active": true, "since": "2026-11-30T16:50:00Z", "last7dSeconds": 11100, "entries7d": 2}
```

`active` is whether the active account is a fallback one; `since` is when the current stint
began (`null` when not on fallback, or when the switch onto it was not recorded);
`last7dSeconds` and `entries7d` cover the rolling 7 days.

`cswap fallback --report --json`:

| Field | |
|---|---|
| `active`, `activeAccountNumber` | Whether the active account is a fallback one, and its number |
| `since`, `currentStintSeconds` | The current stint's start and length, or `null` |
| `todaySeconds`, `last7dSeconds`, `entries7d` | Today (local midnight on) and the rolling 7 days |
| `resetAt`, `sinceResetSeconds`, `entriesSinceReset` | Since `--reset`, or over the whole history when `resetAt` is `null` |
| `lastEntry` | `{"at", "from", "to", "toEmail", "trigger", "detail"}` of the last switch onto a fallback account, or `null`; `detail` is the primaries' state for an auto-switch move |
| `fallbackAccounts` | The numbers of the accounts marked fallback |

`cswap current --json`: `number` (`null` when unmanaged), `email`, `alias` (`null` when none),
`organizationName`, `organizationUuid`, `fallback` and `managed`. With no login it exits `1`
with the error type `NoActiveAccountError`.

`config list --json` lists `autoswitch.fallbackReturnPct`.
