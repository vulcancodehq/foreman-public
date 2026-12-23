# ci(e2e): gate main and releases on the offline macOS suite

## What changed

The public `macos-e2e` job now gates `main`. Its failure fails the run, and so does a missing summary.

A new job, `macos-e2e-summary`, always runs after it. It requires `changes`, `repo-checks` and `macos-e2e` to have succeeded, then checks the uploaded summary with `scripts/macos-e2e/verify-summary.ts`. The verifier treats the summary as untrusted data. It accepts only a set of shards that ran each of the six scenarios exactly once, with every assertion passing and a verified network fence.

`check` depends on both jobs. In the public repository it requires them to succeed, so a skipped suite no longer passes. In the private repository it accepts either the mirror or the local jobs, never a mix.

`mirror-ci` requires both the `check` and `macos-e2e-summary` jobs of the public run, and accepts only runs of the expected workflow file.

A run validated by the private fallback no longer releases by itself. Dispatch `ci.yml` with `allow_fallback_release=true` to authorize the release.

## Why

The suite passed on a hosted `macos-15` runner in under ten minutes, beside `rust`. Until now `check` could stay green while the suite failed or was skipped, and the private fallback could release without any macOS run.

## Decisions

- The suite stays on one shard. The verifier takes the number of shards, so a second one needs no change to it.
- `macos-e2e-summary` downloads into the directory of shard 1. With exactly one match, `actions/download-artifact` v8 extracts into `path` itself and creates no directory named after the artifact. With more than one shard, `path` must be the parent directory.
- The verifier exits with `1` when a summary breaks a rule, including an unknown field, and with `2` when it cannot read or parse one. Both fail the job.
- The scenario list moved from `run.ts` to `lib/plan.ts`, so the verifier does not load the scenarios.
