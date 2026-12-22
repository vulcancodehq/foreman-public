# fix(pair): replay shared screenshot pushes after a lost race

## What changed

The API push helper accepts `--shared-branch` to replay disjoint commits on a moved shared tip, with at most three replays. It refuses overlapping paths, dirty worktrees, Git mode and leases, and synchronizes the clean pictures worktree to the returned head. The implement skill uses this flag for API-mode author screenshots and keeps plain pushes in Git mode. A fetched shared tip may advance beyond the published head; the helper verifies its ancestry and keeps the reported and local head pinned to its own publication.

## Why

Concurrent UI lanes publish independent screenshot directories to `pr-pictures`. A lost ref-update race previously stopped a lane even when its files did not overlap the other lane's changes.

## Decisions

Shared publication is opt-in. Ordinary PR pushes retain their fast-forward and lease behavior. Each replay overlays the original commit's changes from the common base onto the new tip, including files discarded by a later merge. Trees are checked locally, and every shared ref update remains non-forced.
