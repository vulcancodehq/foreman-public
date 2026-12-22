# chore(ci): route release binary builds and PR body check to llm-box

## What changed

- Routed `aarch64-apple-darwin` in `.github/workflows/release-binaries.yml` through `vars.CI_MACOS_RUNS_ON` (falling back to `macos-15`) and `aarch64-unknown-linux-gnu` through `vars.CI_RUNS_ON` (falling back to `ubuntu-24.04-arm`).
- Routed `.github/workflows/pr-body.yml` through `vars.CI_RUNS_ON` (falling back to `ubuntu-latest`) and dropped the retired `foreman ci-profile` generated header.
- Updated `test/native-packaging.test.ts` and `docs/development.md` to reflect the updated runner routing.

## Why

GitHub-hosted `macos-15`, `ubuntu-24.04-arm`, and `pr-body.yml` runs consumed the bulk of the organization's hosted Actions quota even though `llm-box` already provides self-hosted macOS arm64 and Ubuntu 24.04 arm64 runners.

## Decisions

- Whitelisted `release-binaries.yml@refs/heads/main` and `pr-body.yml@refs/heads/main` in the `llm-box` runner group so `workflow_call` from `ci.yml`, manual `workflow_dispatch` on `main`, and `pull_request_target` checks run on `llm-box`.
- Kept `x86_64-unknown-linux-gnu` and `publish` on `ubuntu-24.04` because `llm-box-ci` is arm64-only and `publish` holds `contents: write`.
