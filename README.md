# claude-swap (Rust)

Switch Claude Code between several accounts: a Rust rewrite of
[claude-swap](https://github.com/tyevco/claude-swap) with a cross-platform tray app
and **fallback accounts** (an account used only when every other one is out of quota).

It works on the same data as the Python version (same backup root, `sequence.json`,
Keychain items and `--json` output), so both can run side by side during the move.

**Status: under construction.** Nothing user-facing works yet; see
[docs/architecture.md](docs/architecture.md) for what is ported.

```sh
cargo test --all
```
