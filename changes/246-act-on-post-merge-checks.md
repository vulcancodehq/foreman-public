# feat(coordinator): act on post-merge check results

## What changed

The coordinator runs owed checks after verified merges and maps each result to a response. An open p0 Bug stops ordinary planner and queued admissions while allowing recovery work.

## Why

Post-merge verification can now resolve without a human live-check item, while critical shared failures prevent new ordinary lanes from starting.

## Decisions

The stop uses existing issue type, priority, hold and native relations; it adds no contract label or lint rule.
