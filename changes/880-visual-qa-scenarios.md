# feat(pair): define and validate visual QA scenarios

## What changed

Add the version 1 QA scenario schema and read-only validator with structured findings and review identities. Ship both in standalone Pair distributions and document synthetic populated and unavailable-reference examples. Preserve upgrade and rollback plans from older format-2 distributions that predate the QA assets.

## Why

Historical visual QA needs explicit, pinned implementation, reference, state, environment and acceptance inputs before later replay or assessment can run.

## Decisions

Keep the interface in Pair, separate evaluator metadata from QA-visible fields, and refuse unavailable references. No Foreman runtime or tracker contract changes.
