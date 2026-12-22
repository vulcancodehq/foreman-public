# feat(planner): hold lanes that failed at the attempt limit

## What changed

Live plans and coordinator briefs hold ready issues with failed lane records. Launch refuses them unless `--retry-failed` is used after the ruling.

## Why

Resume marks a lane failed at the attempt limit. Without this hold, an ungated issue can be admitted again before the coordinator escalates it.

## Decisions

The hold is a planner input from the local ledger. A live retry writes a new running record and preserves the attempt count.
