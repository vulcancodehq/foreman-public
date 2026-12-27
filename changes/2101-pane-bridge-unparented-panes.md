# fix(pane-bridge): defer unparented hc panes, format agy transcripts, and quiet cancelled reviews

## What changed

- `foreman-pane-bridge` no longer attaches `herdr.space` or opens orphan `hc` terminals for non-coordinator agents (lanes, designers, code reviews, and QA assessments) when no `--parent`, live `foreman_coordinator=<repo>` terminal, mirrored coordinator pane, or explicit `--hc-space` is available. Live agents wait and nest automatically if a coordinator appears; ended agents dismiss immediately.
- `foreman-protocol` formats Antigravity (`agy`) JSONL `init`, `step_update`, `result`, and `error` records into compact styled lines alongside Claude and Codex.
- Cancelled and stale review jobs map to `done` (short done retention) instead of `error` (24-hour alert retention).

## Why

Standalone `pair review` runs outside a Foreman coordinator were spawning unnamed numbered top-level tabs (`4`, `5`, `6`) in Herdr Desktop spaces, printing raw truncated Antigravity JSON, and lingering for 24 hours with a `Needs you` badge when cancelled.

## Decisions

- Only `AgentRole::Coordinator` auto-discovers a Herdr Desktop space; non-coordinator panes require a live coordinator parent or explicit `--parent` / `--hc-space`.
- `PaneBackend::create` returns `Created::Opened(Target)` or `Created::Deferred` so waiting for a coordinator never logs warnings, leaks Unix sockets, or triggers exponential backoff.
- Antigravity transcript formatting lives in `foreman_protocol::transcript::format_agent_record` so both local `foreman-pane-bridge` and `vps-observe` render `agy` output identically.
