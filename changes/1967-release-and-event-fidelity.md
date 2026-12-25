# fix(supervision): announce failed releases and report accurate lane and replay events

## What changed

- foremand finds the release jobs of a repository that declares no `release` checks, as contract §2 describes. A failed release on the default branch now emits `release_changed` there too.
- A failed `release_changed` carries its `incident`. The checks in health and release incidents carry `run`, `job` and `url` when GitHub provides them.
- A lane that exits 0 with no pull request and no readable result is reported as `failed`, not `completed`.
- The event schema lists the `lane_exited` outcomes that foremand emits, and the contract example uses one of them.
- An event that cannot be read during replay logs a warning with its sequence number. The events after it still arrive.

## Why

A release job failed after `check` had passed and nobody was told, because foremand never looked for release jobs in workflows. Lane and replay events also hid what had happened.

## Decisions

- A sync reads the workflows only when the default-branch head or the configuration has changed. If the read fails, foremand keeps the release checks it found before and tries again.
- A detected release stays advisory: it does not stop ordinary launches.
- After the upgrade, a failed release still in the five-commit window is announced once.
- Stored events and commits without the new fields stay readable.
