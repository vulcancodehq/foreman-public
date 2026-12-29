# feat(telemetry): add route window doctor checks, honest usage separation, and context-rot warning

## What changed

- `foreman doctor` warns in `roles_file` about provider routes that leave `context_window_tokens`, `auto_compact_window_tokens` or `max_output_tokens` unset, and `live_occupancy` adds `usage_reporting`, `assistant_turns`, `tool_calls` and `elapsed_secs`.
- Only the top-level `type` of an oversized harness line can excuse it from a loss, and an unfinished turn no longer shows earlier totals as complete.
- `foremand` logs the harness result, scanner loss and committed park of each ended generation separately, and warns once per generation at 60 assistant turns and once at two review change requests, without acting on the lane.

## Why

Lanes on providers that stream zero usage looked the same as lanes with no or lost usage, and routes without a window went unnoticed.

## Decisions

The new counters stay out of the stored generation metrics, so there is no migration.
