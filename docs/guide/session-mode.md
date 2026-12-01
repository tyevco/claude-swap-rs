# Session mode

`cswap run` launches Claude Code as a stored account **in this terminal only**. The default login,
other terminals and the VS Code extension are left alone. It is marked experimental.

```sh
cswap run 2                   # Claude Code as account 2, here only
cswap run work                # by alias or email
cswap run 2 -- --resume       # arguments after -- go to claude
cswap run                     # the account mapped to this directory
```

## How it works

cswap points `CLAUDE_CONFIG_DIR` at a persistent per-account profile under
`<backup root>/sessions/<num>-<email>/`. Claude Code then reads that profile's config and
credential only; on macOS it derives a separate Keychain item from the path, so each profile has
its own.

By default your `settings.json`, `keybindings.json`, `CLAUDE.md`, `skills/`, `commands/`,
`agents/` and `rules/` are **linked** into the profile, so a `/config` change lands in `~/.claude`.
Conversation history (`projects/`, `history.jsonl`) is shared too, so `claude --resume` lists the
same sessions whichever account you run as.

| Flag | Effect |
|---|---|
| `--no-share` | Don't link settings and the rest (and remove earlier links) |
| `--no-share-history` | Keep this account's history separate for this launch (`run.shareHistory false` for every launch) |
| `--require-session` | Refuse when the account is already the default login |

On Windows, directories are shared as junctions; files are symlinks only with Developer Mode or an
elevated terminal, and copies otherwise.

## Directory mappings

`cswap map 2 ~/work/client` maps a directory (and everything under it) to an account; a bare
`cswap run` there uses it. `cswap map` lists mappings and `cswap unmap` removes one.

The full mechanism is in the `cswap_core::session` doc comment.
