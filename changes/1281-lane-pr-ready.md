# fix(lanes): let lanes and coordinators mark draft PRs ready

## What changed

Allow `gh pr ready <selector>` through the relay only for the registered issue's same-repository PR. Add `foreman pr-ready` with a dry run, JSON output and successful current-head Pair review requirement.

## Why

Draft PRs with completed evidence could stall because a lane could not mark its PR ready and the coordinator had no command for that transition.

## Decisions

Carry the optional issue number in the founder-owned lane registry; records without it retain existing operations but cannot mark ready. Resolve a selector before writing with its numeric PR id. Coordinator writes use the Foreman App and honour a configured reviewer App id.
