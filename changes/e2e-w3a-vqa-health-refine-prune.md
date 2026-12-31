# test(macos-e2e): cover Visual QA v2 ordering, rejection, pass reuse, and main health

## What changed

- The loopback Visual QA scenario checks that every assessment of a head starts only after `Pair review` approves it, to the millisecond, and that a new head with the same pixels reuses the pass without the vision model.
- A lane runs while the contract and the branch rules require `Visual QA`. The vision model finds a blocking discrepancy on its first head, so `Visual QA` fails, `foremand` reports `check_failed`, and the head stays unmerged after `Fixture CI` passes. The resumed lane pushes a head that passes and merges.
- That lane is planned and launched while `main` is failed, which `foreman status` reports. A newer passing run clears the failure through the catch-up read, although GitHub still lists the failed run.
- Changes to `foreman-cli` now also select the live `webhook-races-and-conflicts` suite.

## Why

These steps cross `foremand`, `foreman-reviewerd`, `foreman-qad` and `foreman-diagd`, which the Rust tests replace with fakes.

## Decisions

- The scenario checks that a rejection blocks the merge, not the arming. `foremand` arms at the approval, while the assessment still runs.
- The scripted vision rejects a screen by the size of its change, because its input names no pull request.
- The fake GitHub keeps the latest run of each check suite, as GitHub does.
