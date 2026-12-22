# fix(lanes): use shared liveness in close guards and occupancy

## What changed

Issue and PR close guards and late-conflict disarm use the shared process identity projection. Journal occupancy, activity and activity reports count observed exits as unknown when their end time has not been recorded.

## Why

Stale running ledger rows should not block closure or count as live attempts after their processes exit or their pids are reused. Reads leave the ledger and history unchanged.
