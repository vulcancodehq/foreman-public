# feat(design): check mockup values against committed seed exports

## What changed

Repositories may declare `design.seed_export`. Design lanes read its exact seeded and derived display values, annotate cells and render certified states with seed checks. The renderer refuses all mismatches and records clean checks bound to both input digests. Foreman reports stale or incomplete checks as acceptance-only design defects; uncertified states are exempt.

## Why

Hand-transcribed seed values created reference-data drift that later appeared as blocking Visual QA findings.

## Decisions

Keep contract version 2 and existing config explanation output. Pair evaluates rendered cells; Foreman verifies the committed record without a browser. No declared export or no annotations preserves existing behavior. Seed-check records use declaration `state.id`; declarations sharing an id share one entry.
