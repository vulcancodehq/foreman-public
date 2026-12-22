# fix(launch): gather reads before locked admission

## What changed

Launch gathers GitHub, Pair configuration and identity probe evidence before taking the ledger lock. Admission and the final attempt budget check replay that evidence against the locked ledger. Identity is probed once.

## Why

Slow admission reads held up other ledger writers. A stale gather now refuses with `ledger changed while gathering; retry` rather than reading under the lock or admitting from the unlocked hint.

## Decisions

Keep local authority and grant validation, artefact writes, reservation, checkpoint and spawn under the lock. Capture read failures for the existing refusal precedence and gather fresh retry-ruling evidence before locking.
