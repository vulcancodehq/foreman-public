# feat(visual): report pre-existing QA findings in handover

## What changed

Record each pre-existing PR Visual QA finding by scenario and acceptance detail in the local ledger. Handover groups these warnings by scenario with their correction, review link and first/last-seen dates. Repeated reports refresh the same record; the list keeps the 200 most recently seen findings.

## Why

Recurring warnings need one durable founder-visible record without changing QA gates or automatically filing issues.

## Decisions

Keep recording best effort and compatible with older ledgers and publication answers. Records remain repository-wide and are neither retired nor backfilled. Installed QA and delegated publication Pair copies need updating before live recording is available.
