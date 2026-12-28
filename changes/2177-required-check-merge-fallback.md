# fix(supervision): refuse clean-status merge without passing required checks

## What changed

When GitHub refuses to enable auto-merge because the pull request is in a clean state, foremand now reads live check runs and combined commit statuses on the evaluated head and only falls back to a direct merge when every configured required check passes. Missing, pending, failed, unreadable, or empty required-check configuration refuses the direct merge instead of calling `mergePullRequest`.

## Why

The clean-status fallback previously called `mergePullRequest` without verifying required CI checks on the head, so a pull request whose required checks were missing or pending could merge whenever GitHub reported it clean.

## Decisions

`AutoMerge::Enable` carries the `merge.required_checks` evaluated by `ArmingGates` and `ApprovalPlan` instead of re-reading repository config in the fallback. Check runs are normalized with the shared `(status, conclusion)` helper also used by the snapshot wire mapping, keeping non-completed runs pending, and commit statuses use `normalize_check_state` with only GitHub's pending, success, failure, and error states accepted. Malformed paginated envelopes and malformed status entries are read errors. The check verification runs before the second authority gate so delegated authority is still checked immediately before `mergePullRequest` and is not spent when required checks are unsatisfied. Read failures return `Undecided`; unsatisfied checks and an empty required-check list return `Refused`.
