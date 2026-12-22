# feat(contract): gate Foreman PRs on review and keep main check as health

## What changed

Added optional `health.required_checks` with a fallback to merge checks across admission, status, watch, verification, handover and goal progress. Foreman PRs use review and title gates; hosted checks run on main and gate releases. Test suites preload temporary homes, controlled executable paths, shell startup and synthetic Git configuration.

## Why

Avoid hosted PR validation minutes while retaining default-branch failure detection and portable local evidence.

## Decisions

Contract remains at version 2 because existing conforming configuration could not contain `health`. The coordinator removes the old required `check` rule after review approval and a passing Linux branch run, then upgrades the installed CLI after release before post-merge verification.
