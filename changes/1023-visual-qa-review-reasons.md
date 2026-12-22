# fix(pair): make Visual QA reviews explain every round

## What changed

Visual QA reviews identify each round by scenario, state, viewport, region names and run. Every round shows its outcome, coverage gaps, limitations, notes, decision request and labelled approved-design/capture pair. Repeated coverage gaps appear once. Reason text shortens with report links when publication budgets require it.

Image selection reserves one pair per round before deterministic extras under the 64-image cap. Empty historical image receipts are filled once; nonempty image sets, evidence and verification times are preserved. Screenshot evidence records an optional lowercase kebab-case region name from replay or inspection.

## Why

Repeated scenario names, empty sections and hidden images made review outcomes hard to understand without opening private report data.

## Decisions

Keep verdicts, coverage computation, merge gates and marker formats unchanged. Update every Pair copy that validates or publishes results together (host, lane, reviewer and QA libexec): older bundled schemas reject evidence carrying the new optional `region` field.
