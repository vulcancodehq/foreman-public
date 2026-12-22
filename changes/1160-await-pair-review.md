# feat(visual): wait for Pair approval before UI QA

## What changed

Watch holds UI heads with `waiting for Pair review` until every current-head Pair review check succeeds. Approval releases the hold on the next poll, including after a watch restart. Non-UI, unknown, acceptance-only and default-branch QA retain their existing behavior.

## Why

Replaying heads during code review wastes QA runner capacity and assessment spend when review fixes replace those heads.

## Decisions

Watch passes `--await-pair-review` to the runner using its existing check inputs. The runner applies the hold after classification and before gate preview or replay work. Each hold spends one attempt and only Pair success releases it.
