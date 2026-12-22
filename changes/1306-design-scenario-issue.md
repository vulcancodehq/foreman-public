# feat(visual): scope design scenarios to their product issue

## What changed

Design scenarios can name their owning product issue with an optional positive integer `issue`. Refinement and PR Visual QA select scenarios for the issue being built; default-branch QA defers designs while their owner remains open. Designers record ownership for every new scenario.

## Why

Staged designs must not require an earlier product issue to implement states belonging to a later issue. Existing declarations without ownership keep their behavior.

## Decisions

Keep scenario format version 1. Deploy the updated Pair validator before design workflows write the new field. Pass the current issue number through both refinement structural contexts, as authorized by the coordinator.
