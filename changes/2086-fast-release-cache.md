# ci(release): cancel superseded CI runs and cache public release builds

## What changed

- A newer `ci.yml` run on `main` cancels the active one instead of waiting for it.
- `build-binaries.yml` runs only from `workflow_dispatch` on the public `main`, checks out the release tag, and keeps a Rust cache per target.
- `sync-release` finds its run by workflow, event, branch and tag title. It records the run commit as `mirror_run_head_sha`, and `download-release` checks it with `--expected-run-sha`.
- `pnpm release:status` finds an unrecorded build by its tag title on `main`, then by tag branch for older releases.

## Why

Superseded runs delayed the result of the newest commit. Builds that ran on a tag could not read the cache of an earlier release, so each release compiled every crate again.

## Decisions

- The run commit is read from the discovered run, not before the dispatch, because a CI sync can move the public `main` between the two.
- `queue: max` is removed from `ci.yml` because GitHub refuses it together with `cancel-in-progress: true`.
- `mirror_run_head_sha` is optional in release records, so existing records stay valid.
