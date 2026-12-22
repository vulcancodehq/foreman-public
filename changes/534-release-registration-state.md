# refactor(health): give the release evaluator an explicit per-commit registration state

## What changed

Release recovery selects its deciding commit using a single registration helper with `registered`, `awaiting` and `never` states. Contract §2 describes those states. Existing health and watch behavior and serialized lifecycle results stay unchanged.

## Why

Release recovery had accumulated separate rules for absent, awaiting, skipped and neutral publication checks. An explicit state makes the commit selection easier to follow while preserving those rules.

## Decisions

Keep `headOnly` as the policy switch between judging one release commit and a range of decided commits. Keep registration separate from classification so classification results contain only status, kind and failing checks.
