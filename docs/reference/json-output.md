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
| `cswap service status --json` | The service's status object; the other actions print `{"schemaVersion", "action", "status"}` ([Background service](../use/service.md)) |

## The contract

- Every payload carries a `schemaVersion` (currently `1`).
- A handled error prints `{"schemaVersion":1,"error":{...}}` and exits non-zero.
- Fields are **added, never renamed or removed**. Scripts should ignore fields and event kinds
  they do not know.
- Fields this version adds: `"fallback": true` on [fallback accounts](../guide/fallback-accounts.md)'
  rows, beside `"disabled"`.
