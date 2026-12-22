# fix(lanes): block arming on failed current-head evidence

## What changed

Pair merge planning and Foreman rearming refuse recorded failing evidence-plan commands for the PR's current head. Lanes record pass/fail results in the PR's Checks section, pinned to the tested full SHA. A passing rerun clears its command's failure; results for earlier heads do not apply.

## Why

Passing review and Visual QA previously allowed arming despite a required evidence command failing on the current head. The persisted result now makes the failure visible and blocks both normal arming paths.

## Decisions

Follow contract version 2's existing PR-body marker approach. This adds no required check or lint rule; direct human merging remains outside this gate. Existing PRs without markers retain their behavior.
