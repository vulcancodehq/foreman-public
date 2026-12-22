# feat(ci): add independent Linux process tests

## What changed

Run the serial group and additional liveness and check-running tests on Linux on each main push and manual dispatch, using the pinned Node version and one file at a time.

## Why

Catch Linux-specific process defects alongside the macOS suites.

## Decisions

Use the existing CI_RUNS_ON pool with the established Ubuntu fallback. Keep the job outside main health and release gating until the coordinator promotes it after sustained passing runs.
