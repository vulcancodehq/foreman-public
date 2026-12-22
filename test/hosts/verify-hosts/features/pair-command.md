# pair-command

## Sub-features

Execute the installed Codex config skill; discover Claude’s config command; verify native `pair config show --json` configuration paths and absence of legacy `bin/` runners.
Source: `scripts/distribution/install.mjs`, `packages/pair/hosts/claude/`,
`packages/pair/hosts/codex/`, and `crates/pair-cli/src/local/config_cmd.rs`.

## How to get to it (user POV)

Ask Codex to use the pair:config skill; enter `/pair:config` in Claude Code; invoke `pair config show --json`.

## Driving it with the terminal harness

Run `python3 -B helpers/drive.py pair-command`; inspect terminal captures, fixture tool calls and `pair-command.json`.
Launch and doctor first, always cleanup afterwards, with the same absolute `VERIFY_RUN_DIR`.

## Gotchas

Use the pinned hosts, matching checkout dependencies and a fresh disposable home.
Only loopback Codex responses and Claude menu discovery are covered; no real credentials.
