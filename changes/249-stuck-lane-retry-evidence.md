# feat(supervision): choose stuck-lane retries from failure evidence

## What changed

Resume evidence now includes lane phase, live descendant command activity, and PR check activity. The coordinator skill uses phase and archived attempt evidence to choose a retry or escalate a repeated cause.

## Why

A long test or review can make no commit while still making progress. Distinct failures need distinct recovery steps, and repeated failures should expose the shared premise.

## Decisions

Process start times are compared at whole-second resolution against the last JSONL event, as specified in the issue. The lane attempt limit and launch rules are unchanged.
