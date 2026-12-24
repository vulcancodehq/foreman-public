# feat(ci): add manual secure release dispatch workflow and CLI

## What changed

A push to `main` now only validates. The new `release.yml` workflow runs only on `workflow_dispatch` and cuts the signed release, native binaries and candidate verification. `pnpm release:cut [sha]` checks the commit, shows the planned release and dispatches the workflow. `--dry-run` shows the plan without dispatching.

## Why

Every merge to `main` built a release and ran the hosted macOS sandbox verification, even when several commits were meant to ship together. The founder now chooses when to spend those minutes.

## Decisions

- `release.yml` repeats the CLI's checks before it configures signing, so a dispatch from the GitHub UI cannot release a commit without a passing `ci.yml` run on `main`.
- Only the `origin/main` tip can be released. If publication fails after the release commit is pushed, run `ci.yml` on that commit and dispatch `release.yml` for it.
- Release state records accept `release.yml` and still accept `ci.yml`, which wrote the existing records.
