# feat(release): speed up startup config sync, TTY watch, and held-release retries

## What changed

- `SyncEngine::run_pass` in `crates/foremand/src/ingress/sync.rs` now fetches the default branch and `.github/foreman.yml` before paginating repository issues, populating `repo.config_yaml` promptly after daemon startup or upgrade.
- `pnpm release:status --watch` and `pnpm release:cut --watch` now update in-place via ANSI escape codes when stdout is a TTY (with live ticking durations), keep append-only output for non-TTY logs and `--json`, report job-level durations for `release` and `publish` when available, and print the retry command when a release ends up `held`.
- Added `pnpm release:retry [tag] [--dry-run] [--watch]` (`scripts/retry-release.ts`) to reauthorize a held prerelease via `release-binaries.yml` (`reauthorize_only=true`) and track the new verification run without rebuilding native binaries.
- Lowered the default mirror CI/release poll interval in `scripts/mirror-ci.ts` from 15s to 5s.

## Why

- After a post-upgrade `foremand` restart against a large repository, running `foreman config <repo> --explain` could race full issue pagination (~20s) and fail with `ConfigExplainStatus::Missing`.
- Watching a release repeated the entire status block on every state change, displayed the outer 15-minute `release.yml` wrapper time on the `release` stage, and lacked a single-command way to retry verification on a held prerelease.

## Decisions

- Kept `findRelease` full-page scanning unchanged to preserve draft discovery and duplicate-tag refusal invariants.
- Modeled `afterRequestId` / `afterBinariesRunId` in `release-pipeline.ts` so `pnpm release:retry --watch` waits through the renewal workflow instead of immediately exiting on the superseded failed verification run.
