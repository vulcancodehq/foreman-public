# refactor(foremand): split lane lifecycle and bound shutdown

## What changed

Separated lane admission, launch, resume, supervision, verification, and mirror operations behind the existing lifecycle API. Resume rechecks the supplied goal before starting a replacement process. Batch rollback retires reservations stopped before spawn without charging attempts, and shutdown stops attempts concurrently with a shared ten-second deadline.

## Why

Each transition has one owner through completion or rollback, and a slow lane no longer serializes shutdown for other attempts.

## Decisions

Shutdown reserves time within its deadline to escalate signals and settle stopped lanes. A lane that survives the deadline keeps its persisted process identity and lease for startup recovery.
