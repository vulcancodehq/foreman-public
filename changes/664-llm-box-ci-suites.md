# ci: run the ci.yml validation jobs on llm-box behind CI_RUNS_ON

## What changed

Every `ci.yml` job except `release` reads the organisation variable `CI_RUNS_ON` for its runner, as the title and tracker jobs already do. Set to `["self-hosted","llm-box"]`, Foreman's main validation runs on the self-hosted `llm-box` runners; unset, it stays on `ubuntu-latest`.

## Why

`ci.yml` used about 2,989 of the organisation's 5,537 hosted Actions minutes this month, and the organisation is close to its quota.

## Decisions

`release` keeps its fixed hosted runner so the signing and App keys stay off the shared box. The three-part Foreman split and its test concurrency are unchanged.
