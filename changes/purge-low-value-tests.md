# test: purge low-value tests and speed up the slowest ones

## What changed

- Deleted 62 test functions that could not fail, repeated what the types prove, tested a dependency or a test helper, pinned prose or constants, checked that a removed feature is gone, or duplicated a named test. Trimmed redundant rows and assertions from others.
- Shared read-only Git fixtures between the rows of slow `foremand` tests, removed real one-second waits from `pair` and `foreman-diagd`, and removed one three-second cancellation wait from `foreman-reviewerd`.
- Fixed two flaky tests: `pr_check_enforces_pgid_cancel_normal_exit_reap_and_timeout` and `only_an_absent_daemon_counts_as_offline`.
- Listed the tests that caught real regressions in `docs/testing.md`.

## Why

Half of the red `main` runs since the Rust cutover had no product cause, and every change pays for the whole suite.

## Decisions

- Kept tests that guard the lane security boundary, data migrations, strict parameters and the test environment itself, even where another test overlaps.
- Kept inline tests in files that the root helpers' source digests cover. Changing them would make every upgrade replace unchanged helpers through `sudo`.
