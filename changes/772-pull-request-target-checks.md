# ci: run pull request checks from the default branch workflow

## What changed

`pr-title.yml`, `pr-body.yml` and the ci-profile title and body templates trigger on `pull_request_target` instead of `pull_request`. The drift rule for the two PR checks now requires `pull_request_target` with `edited` and `synchronize` and reports a `pull_request` trigger as workflow drift. A test checks that the generated and live PR check workflows never reference the PR head or a checkout ref.

## Why

A `pull_request` run executes the workflow file from the PR branch, so a lane could rewrite the job or route it onto the self-hosted `llm-box` runners (#771). `pull_request_target` runs the default branch's file while still reporting the check on the PR head, which keeps the checks on `CI_RUNS_ON` and lets the founder restrict the runner group to default-branch workflows.

## Decisions

The checks stay on llm-box rather than moving to hosted runners (#771 D4). `pr-title.yml` is hand-managed since #662 and is edited directly; `pr-body.yml` is regenerated so its ci-profile marker stays valid. The checkout in the title job stays, because under `pull_request_target` it fetches the base branch, so the script that validates a title is always the merged one.
