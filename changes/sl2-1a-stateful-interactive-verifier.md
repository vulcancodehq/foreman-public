# feat(refine): add bound interactive verifier session continuation

## What changed

`foreman refine verifier-session bind` records the drafter and verifier handles of a refinement draft beside its brief context. `foreman refine verifier-session check` returns the bound verifier handle only while the repository, issue, body revision, commit and host still match. The coordinator now continues that verifier after a correction, and the verifier assignment says what it must check again.

## Why

Each correction started a cold verifier that repeated the whole check. Nothing in the CLI stopped a coordinator from continuing a drafter as the verifier.

## Decisions

- Drafter handles accumulate and survive `--reset` and a new brief, so an agent that drafted can never be bound as the verifier of that draft.
- Every brief publication drops the binding, even when its context is unchanged. `check` then reports `fresh`, as it does when nothing was bound.
- `bind` refuses a record that contradicts its brief instead of repairing it.
- Drafter reuse stays deferred.
