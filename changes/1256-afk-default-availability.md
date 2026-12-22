# feat(coordinator): default availability to AFK

## What changed

Coordinator context resolves availability from explicit `--interactive` or `--afk`, then founder-local `coordinator.json`, then AFK, reporting the source. Entry translates requests for interactive supervision and forwards explicit availability flags. Compaction recovery reloads availability from context.

Default-sourced AFK reports initial readiness gaps once and continues supervision, parking uncovered calls. Explicitly selected AFK retains its startup readiness gate and Codex AFK still requires a persistent command session.

## Why

Unattended supervision should be the default, including after compaction, while founders can opt into interactive supervision for a session or persistently through configuration.
