# refactor(test): exercise production guards instead of test-local logic

## What changed

Watch attention tests drive repeated production polls and inspect durable event records. Concurrent launch tests synchronize unlocked admission and keep the first process live so the locked slot check decides admission. Verify, ledger and authority cases assert the specific policy or refusal they name. Resume retains its existing missing-correction coverage and narrows the CLI argument case to the errors it reaches.

The unused non-head-only health policy mode is removed; health fixtures now exercise production release semantics.

## Why

The audit found tests that passed while production guards could be removed. Scratch mutations demonstrate that these cases detect broken production behaviour, while the release characterization suite preserves existing behaviour.

## Decisions

Use existing launch dependency hooks to synchronize gathering, with request-specific goals and the test process as a live process identity. No new production injection point is needed.
