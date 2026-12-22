# install

## Sub-features

Register the local marketplace; install Pair; compare enabled state and every installed file.
Source: `scripts/distribution/install.mjs`, `packages/pair/hosts/claude/`,
`packages/pair/hosts/codex/`, and `packages/pair/skills/`.

## How to get to it (user POV)

Run the release installer’s plan for Codex or Claude Code, then execute its marketplace and plugin commands.

## Driving it with the terminal harness

Run `python3 -B helpers/drive.py install`; inspect `install.json`.
Launch and doctor first, always cleanup afterwards, with the same absolute `VERIFY_RUN_DIR`.

## Gotchas

Use the pinned hosts, matching checkout dependencies and a fresh disposable home.
Only loopback Codex responses and Claude menu discovery are covered; no real credentials.
