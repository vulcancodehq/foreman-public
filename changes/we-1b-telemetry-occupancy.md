# feat(telemetry): capture lane occupancy, compaction, token billing and route metadata

## What changed

- `foremand` reads the output of a lane to its end instead of stopping at the thread ID, and stores the tokens, compactions and context limits of each generation.
- `foreman telemetry export` and the generation listings have eight new optional fields: `peak_input_tokens`, `context_window_tokens`, `auto_compact_tokens`, `compaction_count`, `uncached_input_tokens`, `cached_input_tokens`, `cache_creation_input_tokens` and `output_tokens`.
- Migration `0021_generation_occupancy` adds the columns. Existing generations have `null`.

## Why

Changes to resume, context limits and routing need measurements of how full a lane's context gets and what its tokens cost.

## Decisions

- A value that the harness did not report, or that lost output may have changed, is `null` and never an estimate.
- Codex reports the sum of all calls in a turn. It is billed, but it is not occupancy, so Codex has no peak.
- Codex and Antigravity totals of a resumed thread include its earlier use, so they are left out.
- Claude totals come from `result.usage`, which covers one turn of the main thread. `modelUsage` also covers subagents, but it includes earlier runs of a resumed session.
