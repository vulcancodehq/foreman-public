# feat(cli): install host-specific Foreman skills and refresh them on upgrade

## What changed

Use `foreman skills install` to render and link skills for Claude Code, Codex and Antigravity. Preview with `--dry-run` or check for drift with `foreman skills status`. Upgrades refresh all three hosts.

## Why

Antigravity previously picked up the Codex instructions through the shared skills directory. Each host now has its own render and operator-owned destinations stay intact.
