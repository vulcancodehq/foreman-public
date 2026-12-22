# fix(test): await rejection assertions and enforce them in lint

## What changed

Await the three floating rejection assertions and match each invalid hold argument to its expected error. Code lint now rejects standalone calls to `assert.rejects` and `assert.doesNotReject`.

## Why

Rejection assertions must settle within their tests and check the intended failure reason.

## Decisions

Run a local Oxlint JavaScript plugin in a separate lint pass, so formatting still enables only its spacing rule.
