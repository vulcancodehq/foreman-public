# feat(scenarios): grade coordinator watch-event command sequences

## What changed

Added 18 simulated watch-event scenarios, command-sequence graders, coverage reporting and an event-row mutation regression. Reduced coordinator phrase tests to structural and safety checks, with explicit dispositions for prose-only coverage.

## Why

Coordinator prompt changes need evidence of command order and safety boundaries. Phrase assertions alone pin wording without demonstrating behaviour.

## Decisions

Keep live evaluation manual. Synthetic GraphQL-backed reads grade command attempts, and the scripted scenarios do not establish real-model adherence.
