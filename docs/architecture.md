# Architecture

A map: which crate and module owns what, and the rules that hold across the codebase. How a
mechanism works lives in the doc comment of the module that owns it.

The design is the Python version's, ported module for module; its
[architecture page](https://github.com/tyevco/claude-swap/blob/main/docs/architecture.md)
describes the flows (usage collection, a switch, token refresh, session mode, sign-in,
auto-switch) that this codebase reproduces.

## Crates

| Crate | Holds |
|---|---|
| `crates/core` (`cswap-core`) | Everything with account logic. Synchronous; no async runtime. |
| `crates/cli` (`cswap`) | Argument parsing and rendering. Binaries `cswap` and `claude-swap`. |
| `apps/tray` | Tauri tray app and dashboard (not started). Thin commands over `cswap-core`. |

## Modules of `cswap-core`

| Module | Ports | Holds |
|---|---|---|
| `env` | test fixtures in `conftest.py` | `Env`: home, env vars, platform, Keychain, clock; the sandbox write guard |
| `locking` | `locking.py` | cswap's `FileLock` (flock / LockFileEx), interoperable with Python cswap |
| `claude_locks` | `claude_locks.py` | Claude Code's proper-lockfile directory locks: credential pair, config lock |
| `clock` | | `Clock`, `SystemClock`, `FakeClock` |
| `keychain` | | `Keychain` trait and `MemoryKeychain` |
| `fsutil` | `fsutil.py` | Atomic publish, Windows-tolerant replace/read, symlinks and junctions |
| `http` | `urllib` + `truststore` | The HTTP client (ureq, OS trust store), loopback-only guard for tests |
| `lines` | `lines.py` | Per-window switch lines, line headroom, the binding window |
| `macos_keychain` | `macos_keychain.py` | `SecurityKeychain`: the `Keychain` trait over `/usr/bin/security` |
| `oauth` | `oauth.py` | Token refresh, profile, usage endpoint and header probe; usage readings and their windows |
| `spawn` | `spawn.py` | Helper processes with a timeout |
| `paths` | `paths.py` | Claude Code's config and credential paths, the backup root, legacy migration |
| `poll_policy` | `poll_policy.py` | Usage-endpoint cadence: intervals, 429 backoff, scoped-probe pauses |
| `pyjson` | `json.dumps` | JSON text byte-for-byte as Python writes it |

Not yet ported: `credentials`,
`process_detection`, `subscription`, `usage_store`,
`pace`, `snapshot_source`, `models`, `switcher`, `printer`, `json_output`, `settings`,
`autoswitch`, `signin`, `session`, `mappings`, `transfer`, `migrations`, `update_check`.

## Rules that hold everywhere

- **No process globals.** Core code reads home, env vars, platform, Keychain and clock from
  `Env`, so tests run in parallel against isolated homes.
- **Every write is checked.** `Env::check_write` on the final target; a sandboxed `Env`
  refuses anything outside its root.
- **Lock order.** cswap's lock, then Claude Code's credential lock, then its config lock.
- **No network under a lock**, except the active account's token refresh inside Claude
  Code's credential lock.
- **A used refresh token's successor is never dropped.**
- **A live credential enters a slot only when it is known to belong there.**
- **Collection and the engine tick never fail outward.** A failure becomes a state or event.
- **Surfaces hold no account logic.**
- **Paths come from `paths`.** Never hardcode `~/.claude`.
