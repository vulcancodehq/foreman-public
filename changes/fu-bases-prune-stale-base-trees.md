# feat(workspace): prune stale base trees and snapshots after pre-warming

## What changed

- After each base pre-warm, foremand removes the repository's oldest base trees and their Git snapshots. It keeps three, and never removes the base it just built or the one at the current default head.
- Pruning also removes Git snapshots whose base tree is already gone. Links, staging entries and names it does not know stay as they are.
- Removing a base tree now renames it aside before deleting it, so a crash cannot leave a partial tree that a later launch takes for a complete one.

## Why

Pre-warming builds a base for every move of the default branch, so `bases_root` grew without limit.

## Decisions

- The limit is fixed at three. The two spares serve launches still finishing on a superseded commit and give the next snapshot recent packs to reuse.
- Pruning runs only in the background pre-warm task, never during `launch` or `doctor`. A failure is logged and does not affect the pre-warm.
