# fix(watch): wake on failed required checks after lane exit

## What changed

Watch and status detect failed configured required checks on an armed PR’s current head after its lane exits, including after successful Pair review. Coordinator guidance diagnoses these alerts through existing check-failure and recovery playbooks.

## Why

An exited lane could leave an armed PR blocked indefinitely without waking the coordinator. The shared predicate now covers check runs and legacy statuses while preserving head-and-attempt deduplication and GitHub outcome precedence.
