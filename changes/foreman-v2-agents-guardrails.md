# docs(agents): add Foreman v2 architecture invariants and anti-spiral guardrails

## What changed

`AGENTS.md` now records Foreman v2 performance budgets, isolation rules, shared code and storage constraints, and macOS shell conventions. It also covers live verification, follow-up scope, review approval, CI flakes and Rust build verification.

## Why

Recent launch fixes grew into several follow-up PRs before anyone retried the failing command on a restricted macOS account. That delayed discovery of the next launch blocker.

## Decisions

The founder chose to put the v2 invariants and delivery guardrails in `AGENTS.md` before the remaining post-Rust stabilization waves so every new worktree inherits them.
