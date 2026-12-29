# feat(store): add atomic per-issue relation replacement for delta sync

## What changed

- A catch-up sync now reads sub-issues and blockers only for the open issues that changed since the last sync, or whose stored version was missing or outdated. Before, one changed issue made it read them for every open issue.
- It still reads every open issue on the first sync after a start, for a recovery, while earlier relation reads are incomplete, and when five minutes have passed since the last full read.
- The store replaces relations per issue and kind, in one transaction. An issue with no relations left on GitHub loses its own, and other open issues keep theirs.
- Every sync that stores relations also removes those that closed issues hold. Relations of other issues that point to a closed issue stay.
- An issue that opens while a sync reads relations keeps what is stored for it. Relations then count as incomplete until a full read, which follows as a recovery.
- When GitHub fails to return some relations, or cuts them short, only those stay as they were. What was read in full is stored.
- A relation written by a webhook or a command during a sync is no longer overwritten by the sync's older read. The store also refuses a read older than the last one it applied.
- `docs/commands.md` now describes how commands behave while a GitHub rate limit pauses catch-up, and which escalated issues `foreman refine --next` skips.

## Why

One changed issue cost two requests for every open issue. A failed read for one issue also discarded what GitHub returned for all others.

## Decisions

- The full read stays at five minutes, because GitHub may not report a changed blocker as a change to the issue.
- The order of relation writes is kept in memory for each edge. It only has to outlive a read in flight, so it needs no migration.
- The store decides which issues are open when it writes, not when the read began. The unused replacement of all relations of one kind is removed, because it deleted relations of issues that nobody had read.
