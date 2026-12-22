# enable

## Sub-features

Install Pair; start fresh Codex and Claude Code terminals; discover installed commands.
Source: `scripts/distribution/install.mjs`, `packages/pair/hosts/claude/`,
`packages/pair/hosts/codex/`, and `crates/pair-cli/src/lib.rs`.

## How to get to it (user POV)

Open Codex and ask for the fixture message; open Claude Code and enter `/pair:config`.

## Driving it with the terminal harness

Run `python3 -B helpers/drive.py enable`; inspect both session captures and the loopback request containing the installed config skill.
Launch and doctor first, always cleanup afterwards, with the same absolute `VERIFY_RUN_DIR`.

## Gotchas

Use the pinned hosts, matching checkout dependencies and a fresh disposable home.
Only loopback Codex responses and Claude menu discovery are covered; no real credentials.
