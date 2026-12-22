# refactor(foremand): split tracker body planning and writes

## What changed

Tracker commands share patch verification and label updates. Live validation reads issue state, sub-issues, duplicate targets, and re-landing blockers from GitHub. Not-planned and duplicate closures check cached pull request state for open or merged pull requests. Lane retirement releases its port lease in the same store transaction as the state transition.

## Why

Invalid supersession links could withdraw an otherwise valid scope amendment. Stale issue records could also change a live tracker decision, and a failed retirement could leave its lane without a port lease.

## Decisions

Scope-amendment checks use the contract parser to resolve decision links and match quoted requirements. A decision with an invalid authority line and no valid receipt produces a `scope-amendment-malformed-receipt` refusal. Dry runs use the local snapshot.
