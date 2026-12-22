# feat(distribution): add an installed host verification recipe

## What changed

Add install, enable and pair-command checks around the imported real-host session harness, with disposable homes, loopback responses, retained evidence and safe dependency-link cleanup. Add recipe validation and synthetic runner coverage, plus local real-host runner checks.

## Why

The coordinator needs a named post-merge check for installed Pair sessions without writing to the operator’s host configuration.

## Decisions

Write original recipe files under test/hosts rather than publishing a development recipe as a skill. Reuse matching checkout dependencies and pinned hosts offline. Foreman owns orchestration and attempt outcomes.
