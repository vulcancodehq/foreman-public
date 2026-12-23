# ci(e2e): run the offline macOS suite in shadow mode on the public mirror

## What changed

`ci.yml` has a new job, `macos-e2e`. It runs `scripts/macos-e2e/run.ts` with both suites on one `macos-15` runner, beside `rust`. It runs only in `vulcancodehq/foreman-public`, on every push and manual dispatch, whatever changed.

A connected step builds the artifacts. A separate step then runs the suite offline, and only that step opts in to changing the host. The job has read-only access to the repository, keeps no Git credentials after checkout, and uses no secrets and no caches. It uploads one file, the synthetic run summary, for one day.

The job gates nothing yet. `check` does not depend on it, and its failure does not fail the run.

## Why

No scenario has run on a hosted runner yet. A red `check` on `main` stops ordinary admission, so the suite must first show that it passes there, and how long it takes.

## Decisions

- The two long steps have their own time limits, which together are below the job limit. GitHub cancels a job that reaches its own limit, and `continue-on-error` does not cover a cancelled job, so a hang would have failed `mirror-ci`.
- `mirror-ci` waits for the whole public run, so this job can delay it. It stays within the same 40 minutes as `rust`.
- The job omits `rust-cache`, because a cache must not be saved after privileged tests. Each run therefore builds from scratch.
- A missing summary is only a warning in shadow mode. Requiring the summary and adding the job to `check` follow after the hosted runs pass.
