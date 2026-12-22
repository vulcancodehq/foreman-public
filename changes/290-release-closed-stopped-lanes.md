# feat(lanes): release a stopped lane's slot when its issue closes

## What changed

Stopped lanes hold planner slots only while their issues are open. Running lanes still retain slots after closure. Plain `verify` can preview and record closed stopped lanes without merged PRs as abandoned in the ledger and journal, preserving their sessions, allocations and worktrees. Status drops these lanes; lanes and handover show the recorded abandonment.

## Why

Closing a stopped lane's issue previously left its slot occupied indefinitely and required a manual ledger edit. The coordinator now uses a verify dry run followed by plain verify to record the release.
