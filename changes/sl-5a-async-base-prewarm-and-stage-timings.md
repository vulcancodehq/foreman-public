# feat(workspace): add async base snapshot pre-warming and per-stage provisioning timings

## What changed

- When a repository's default branch moves, foremand builds the base that the next launch needs in the background: the mirror commit, the sealed base tree, the Git snapshot and the lane read grants. Syncs, catch-ups, push webhooks and merge webhooks all trigger it.
- The `lane batch launch finished` log line now reports `git_refresh_ms`, `acl_repair_ms`, `clone_ms`, `mode_restore_ms` and `git_setup_ms`, with `base_cache_hit`, `snapshot_cache_hit` and `acl_cache_hit`. A `base pre-warm finished` line reports the background build.

## Why

The first launch after a merge built the base tree while the operator waited. The timings show which stage to improve next.

## Decisions

- One worker builds one repository at a time. Moves that arrive during a build collapse into one build of the latest head.
- A failed build is logged and changes nothing else. The launch builds the base itself, as before.
