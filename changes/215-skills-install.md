# feat(skills): add foreman skills install to link the packaged skills

## What changed

Added a command that links packaged skills for Codex and Claude Code, with dry run, JSON output, stale-link repair and operator-owned path protection.

## Why

Founders can make all skills available immediately after a global CLI install and keep them aligned with CLI upgrades.

## Decisions

Kept init's existing single-host install behavior while sharing link creation and package path logic.
