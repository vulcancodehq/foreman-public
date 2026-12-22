# test(scenarios): add behavioral entry and lane principle regression scenarios

## What changed

Added an isolated sequential scenario runner with simulated, loopback and explicit live modes, observable action/artifact graders and revisioned JSON reports. CI covers the stage 2 catalogue, negative controls and deliberate route/comment-rule regressions. Local host tests cover headless entry expansion, resume, read-boundary probes and a Codex claim-only loopback run.

## Why

Routing and coding guidance need observable evidence beyond prompt-text assertions. Simulations establish fixture and grader behavior while reports explicitly distinguish them from real-model evaluations.

## Decisions

Use headless drivers: both pinned hosts expand the entry and resume sessions. Document the live read-isolation limit because Codex workspace-write permits the outside-lab synthetic canary read. No real-model calls were made.
