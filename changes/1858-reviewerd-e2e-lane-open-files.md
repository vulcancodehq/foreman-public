# fix(reviewerd): raise the open-file limit for discussion tests

## What changed

The `reviewerd_e2e` harness raises the test process's soft open-file limit once before opening a reviewer service. Failed jobs log their state, error and process limits before the harness asserts that the job consumed its scripted answers.

## Why

Concurrent review and discussion tests could exhaust the 256-descriptor limit inherited by sandboxed macOS lanes.
