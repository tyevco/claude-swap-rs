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
| `crates/cli` (`cswap`) | Argument parsing (`parse`, ports `cli.py`'s parsers; commands not yet ported) and rendering. Binaries `cswap` and `claude-swap`. |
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
| `macos_keychain` | `macos_keychain.py` | `SecurityKeychain`: the `Keychain` trait over `/usr/bin/security` |
| `spawn` | `spawn.py` | Helper processes with a timeout |
| `paths` | `paths.py` | Claude Code's config and credential paths, the backup root, legacy migration |
| `credentials` | `credentials.py` (+ `session.keychain_service_name`, `_keychain_services`) | `CredentialStore`: active credential read/write routing, managed API keys, per-account backups and `.prev`, the unclaimed stash, Keychain capability and backoff |
| `signin` | `signin.py` (+ `session.read_config_dir_credentials` strict read, `delete_macos_keychain_entry`, `oauth.extract_oauth_data`) | `claude auth login` in a scratch profile under the backup root; reads back the account and credential, then removes the directory and its Keychain item |
| `mappings` | `mappings.py` (+ `models.get_timestamp`) | `MappingStore`: `mappings.json`, directory → (email, organizationUuid), nearest-ancestor resolve |
| `pyjson` | `json.dumps` | JSON text byte-for-byte as Python writes it (compact and `indent=2`, `ensure_ascii`) |
| `process_detection` | `process_detection.py` | Running Claude Code sessions and IDE instances; pid liveness and pid-reuse checks |
| `pace` | `pace.py` | Weekly usage pace: ahead-of-pace marker, exhaustion projection |
| `settings` | `settings.py` | `settings.json` / `settings.local.json`: specs, forgiving loads, strict `config set` |

Not yet ported: `oauth`, `subscription`, `usage_store`, `poll_policy`, `lines`,
`snapshot_source`, `models`, `switcher`, `printer`, `json_output`, `autoswitch`,
`session`, `transfer`, `migrations`, `update_check`.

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
