# feat(visual): report changed parts no owed scenario checks

## What changed

Visual QA can list changed UI files linked to screens outside the owed scenarios. The founder-channel text helper links files to scenario acceptance details; Foreman checks exact membership and publishes bounded advice beside designed states not checked.

## Why

A passing Visual QA result should show which known application screens its scenarios did not cover. The advice works for web and React Native without changing scenarios, verdicts or conclusions.

## Decisions

Successful answers use a private head/input cache. Dry-run misses and helper failures omit advice. Install the updated Pair schema on QA, lane and operator accounts before deploying Foreman to repositories with scenarios.
