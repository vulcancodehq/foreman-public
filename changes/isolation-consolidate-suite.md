# test(isolation): consolidate multi-host isolation suite with shared harness and table-driven tests

## What changed

- Consolidate `crates/foremand/tests/integration/multi_host_isolation.rs` using shared fixture helpers (`seed_repo`, `seed_lane`, `seed_pr_files`, `send_pr`, `send_check`, `wait_lane_exit`, `rearm_params`, `apply_params`, `review_job_json`) and a table-driven matrix for `scoped_pr_only_protection_in_foremand_ignores_unrelated_and_fails_closed`, preserving every behavioral assertion and concurrency race test.
- Compact the inline `concurrent_watch_reconcile_preserves_exit_handoff_notes_and_bound_lane_rejects_stale_head` test in `crates/foremand/src/core/pr_only.rs`.

## Why

Part 3 of 3 atomic refactors reducing the multi-host isolation code footprint from PR #2097 without losing any test coverage.
