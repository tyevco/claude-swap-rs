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
| `crates/cli` (`cswap`) | Ports `cli.py` and `logging_config.py`: argument parsing (`parse`), command behaviour and `main()`'s process setup (`commands`, `lib`; `tui`, `watch` and `menubar` open the tray app, `app`), `cswap upgrade` from GitHub releases or Homebrew (`upgrade`, ports `run_self_upgrade`), `cswap auto`'s event rendering and Ctrl-C/SIGTERM stop (`auto`, `signals`), `cswap service` (`service`), the rotating log file (`logging`). Binaries `cswap` and `claude-swap`. |
| `apps/tray` (`cswap-tray`) | Replaces `menubar.py`, `launch_agent.py`, `app_bundle.py` and `tui/`: the Tauri tray app and dashboard (Svelte frontend in `apps/tray/src`). Thin commands over `cswap-core`; hosts its auto-switch engine in-process, or shows the background service's when `cswap service` is installed; updates itself from GitHub releases (`tauri-plugin-updater`). Module map in `src-tauri/src/lib.rs`; behaviour in [tray app](../use/tray.md). |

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
| `credentials` | `credentials.py` (+ `session.keychain_service_name`, `_keychain_services`) | `CredentialStore`: active credential read/write routing, managed API keys, per-account backups and `.prev`, the unclaimed stash, Keychain capability and backoff |
| `signin` | `signin.py` (+ `session.read_config_dir_credentials` strict read, `delete_macos_keychain_entry`) | `claude auth login` in a scratch profile under the backup root; reads back the account and credential, then removes the directory and its Keychain item |
| `mappings` | `mappings.py` | `MappingStore`: `mappings.json`, directory → (email, organizationUuid), nearest-ancestor resolve |
| `pyjson` | `json.dumps`, `repr`, `round`, `:g` | JSON text byte-for-byte as Python writes it (compact and `indent=2`, `ensure_ascii`, float `repr`); `repr()`, `round(x, n)` and `f"{x:g}"` for Python-identical messages and values |
| `models` | `models.py` | Alias, threshold and priority validators; `AccountPolicy`, `AccountInfo`, `AccountSnapshot` (with `disabled` and `fallback`), `AccountsSnapshot`, `SwitchTransaction` state; `get_timestamp` |
| `printer` | `printer.py` | `Printer`: colour decision (`NO_COLOR`, `FORCE_COLOR`, a tty flag the caller passes) and theme as a value; styled text, error and warning lines; process-display helpers |
| `json_output` | `json_output.py` (+ the switcher's list/status/switch payload builders) | The `--json` contract: account rows, usage projection and its inverse for import, list/status/switch payloads, error envelope |
| `process_detection` | `process_detection.py` | Running Claude Code sessions and IDE instances; pid liveness and pid-reuse checks |
| `pace` | `pace.py` | Weekly usage pace: ahead-of-pace marker, exhaustion projection |
| `settings` | `settings.py` | `settings.json` / `settings.local.json`: specs, forgiving loads, strict `config set` |
| `poll_policy` | `poll_policy.py` | Usage-endpoint cadence: intervals, 429 backoff, scoped-probe pauses |
| `usage_store` | `usage_store.py` | `UsageStore`: `cache/usage.json` per-account readings and fetch state; leases (`reserve`/`record`), backoff, dead-token strikes, imported-reading holds |
| `cache` | `cache.py` | Timestamped JSON cache files under `<backup_root>/cache` |
| `update_check` | `update_check.py` (`check_for_update`) | The passive newer-version hint: latest GitHub release of `claude-swap-rs`, cached in `cache/update_check.json`; Homebrew-aware upgrade hint |
| `subscription` | `subscription.py` | Plan label and expiry from `/api/oauth/profile`; `PlanStore` (`subscription_plans.json`) paced on its own clock |
| `session` | `session.py` | Session profiles (`cswap run`): profile paths, the stale marker, profile credential and identity reads, liveness; `SessionManager`: the launch (`launch`/`run`/`exec_default`, the same-account fast path, an injectable `Executor`), the bootstrap and `claude auth status` validation, sharing `~/.claude` items by link or copy with a manifest, the `mcpServers` mirror, merging a profile's own history under the migration lock |
| `switcher` | `switcher.py` (`ClaudeAccountSwitcher`) + `models.SwitchTransaction.rollback` | `Switcher`: the roster (`sequence.json`), aliases, per-slot backups, swap/move, per-account policy (`disabled`, `fallback`, `threshold`, `priority`), the refresh-token consume gate and stash adoption, capture guards, add/login/remove, the usage collector (with the active account's locked refresh), `list` and `status`, `switch` (rotation, `best`, `next-available`, fallback accounts) and `switch_to`, the switch transaction (outgoing-credential ownership, locked backup and activation, rollback), `purge` |
| `switch_history` | (Rust only) | `switch_history.jsonl`: one record per switch that lands (trigger, from/to, fallback flags), appended by `Switcher::perform_switch` under its own leaf lock after the switch's locks are released; the fallback usage report (`cswap fallback --report`, the `fallback` summary of `list`/`status --json`, the dashboard card) |
| `snapshot_source` | `snapshot_source.py` | `SnapshotSource`: the dashboards' read path, one reconciled `AccountsSnapshot` per take (store-paced; a late older reading never replaces a newer one), plan refresh for store-only shells; `account_identity` |
| `autoswitch` | `autoswitch.py` (`AutoSwitchEngine`) | The auto-switch engine: per-tick adaptive collection, triggers, cooldown and hysteresis, the strategies' rankings, the no-return bar, fallback accounts, the two-phase commit, freshening through the consume gate, quarantine and the health counters (`autoswitch_state.json` under its own lock), the event stream and `--once` outcomes, the loop. Rules: [auto-switch rules](auto-switch.md) |
| `transfer` | `transfer.py` | `export` / `import` (envelope format 1: slim or `--full` credentials and config, `--account`, dead-token heal, `--force`), `import-usage` (another machine's `list --json` through `UsageStore::adopt`, `--hold`) |
| `service` | `launch_agent.py` (its lessons, for a new daemon) | `cswap service`: the per-user background service running `cswap auto --json` (launchd LaunchAgent, systemd user unit, logon scheduled task through `conhost --headless`), its stamp, status and the upgrade re-point. Commands: [background service](../use/service.md) |
| `demo` | | The `demo` feature (debug builds only): a sandboxed store seeded with fictional accounts and held usage readings, for screenshots and docs |
| `migrations` | `migrations.py` | Run-once migrations recorded in `.migrations.json` (run by `Switcher::new`): the pre-0.19 macOS Keychain move from service `claude-code` to `claude-swap` |

Every module of the Python version is ported.
