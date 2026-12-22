# feat(lanes): share coding and comment principles across implementation and review

## What changed

Fresh, resumed and notified lanes receive shared coding principles. Pair implementation and review fixes inspect changed comments and run a narrow diff check before pushing; existing PR review judges redundant narration with evidence.

## Why

Keep behavioural code and tests concise while preserving useful rationale, constraints and tooling directives, and keeping review history in PR responses.

## Decisions

Pair owns the canonical text; a drift test checks Foreman's prompt copy. The detector operates only on added comment lines and leaves semantic judgments to review. No new review role or runner subcommand is added.
