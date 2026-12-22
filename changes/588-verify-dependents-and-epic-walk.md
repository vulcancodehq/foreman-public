# feat(verify): report merged dependents and close completed parent Epics

## What changed

Verify reports running dependent lanes and whether they started before each verified merge. The opt-in `--close-completed-epics` walk closes completed parents through the existing guarded issue-write path and reports ungated non-Epic parents. Reconcile includes the flag; the coordinator consumes verify output and queues existing merged-dependency causes.

## Why

Blocker matching and hierarchy walking are mechanical work that should not depend on coordinator memory.

## Decisions

Reuse the durable notice queue and completed-Epic closure guards. Held lanes retain their status-based recovery procedure. Walk failures remain notices after local merge recording and cleanup.
