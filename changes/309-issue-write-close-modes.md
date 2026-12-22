# feat(issue-write): close completed Epics and decided issues through the App

## What changed

Added validated completed-Epic, not-planned and duplicate closure modes, with dry-run arguments and App writes. Coordinator guidance closes completed parent Epics after verified merges and follows recorded closure decisions.

## Why

Completed containers and decided issues should not stall unattended supervision waiting for the founder to run a close command.

## Decisions

Kept the merged-PR closure path unchanged. New modes refuse incomplete evidence and open children. Decision closures accept recorded decisions through the App; founder credential writes retain their separate authority restrictions.
