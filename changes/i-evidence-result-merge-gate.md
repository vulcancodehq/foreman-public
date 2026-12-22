# fix(supervision): enforce PR-body Evidence result markers in merge-plan and arming gates

## What changed

Pair merge planning, Foreman rearm, and post-approval arming now refuse unresolved `Evidence result: fail` markers. A later applicable pass or valid `Evidence covers:` assertion clears the failure under the repository's evidence repeat policy.

## Why

The v2 arming paths could proceed on an approved head even when its PR body reported a failed verification command.

## Decisions

The reviewer and Foreman use the same contract evaluator. The reviewer fetches the PR body from GitHub and verifies the live head before deciding whether to arm. Pair uses its existing effective configuration, including launcher precedence.
