# feat(hold): record coordinator holds and derive their state

## What changed

`foreman hold` records a native blocker and dated coordinator decision idempotently, refusing unsafe body edits and legacy questions. Status lists active and ended holds; state, planning and reconcile share the same hold parser. Coordinator recipes use the command and structured status entries.

## Why

Holds must survive coordinator restarts and compaction without relying on the model to interpret free text.

## Decisions

Keep the existing contract decision grammar, founder-owned hold label and native-blocker occupancy rules. Legacy coordinator hold headings remain readable. Only stopped, exited or handed-back lanes retain ended holds in status for continuation.
