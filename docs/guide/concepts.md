# Accounts and slots

## The live login

Claude Code keeps its login in two places: the OAuth credential (in the login Keychain on macOS,
in `~/.claude/.credentials.json` elsewhere) and the account record in `~/.claude.json`. cswap
calls these the **live login**. A switch replaces both, holding the same locks Claude Code takes,
so it never collides with a token refresh.

## Accounts and slots

Each account cswap manages has a numbered **slot** (1, 2, 3, ...). A slot holds a backup of that
account's credential and config, and is what you name in commands: `cswap switch 2`, or the email,
or an alias set with `cswap alias 2 work`.

- `cswap add` adds the account Claude Code is signed in as now.
- `cswap login` signs in to another account in a scratch profile and adds it, leaving the active
  login alone.
- `cswap add-token` registers a setup token or API key.
- `cswap swap` and `cswap move` renumber slots.

## The backup root and `sequence.json`

Slots live under the **backup root**: `~/.claude-swap-backup/` on macOS and Windows, and
`$XDG_DATA_HOME/claude-swap/` (default `~/.local/share/claude-swap/`) on Linux and WSL. The roster of accounts, their order and which one is active is `sequence.json` in
that folder; per-account settings (`disabled`, `fallback`, `threshold`, `priority`) are keys on
each account's record there. Settings for auto-switch and the CLI are `settings.json` beside it
(`cswap config path`). How paths are resolved, including `CLAUDE_CONFIG_DIR`, lives in the
`cswap_core::paths` doc comment.

## Per-account policy

| Command | Effect |
|---|---|
| `cswap disable N` / `enable N` | Hold an account out of rotation, or put it back |
| `cswap fallback N` | Use it only when every other account is out ([Fallback accounts](fallback-accounts.md)) |
| `cswap threshold N 85` | Its own switch-away line |
| `cswap priority N 10` | Its tier for the `priority-consume-first` strategy |

The exact rules are in [Auto-switch rules](../reference/auto-switch.md).
