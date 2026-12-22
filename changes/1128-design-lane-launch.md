# feat(lanes): launch design issues with the designer skill and role

## What changed

Ready design issues launch with the configured design skill and Pair designer model and effort, using only primary capacity. Their prompt names the product and its tracked design inputs. Plan and state mark design items and retain the shared parallelism limit.

Launch records each lane's skill alongside its model and effort. Resume retains these settings and rebuilds the design context; older records without a skill remain readable and use the implementer skill.

## Why

Design work needs the founder-selected designer settings and must wait for capacity rather than use an implementer fallback.

## Decisions

Capacity holds apply per role, while route exhaustion marks remain shared. Launch includes the same optional product design marker as plan and state so its human output can identify the designer independently of custom skill names. Existing lifecycle, queue, notify and supervision mechanisms continue to use the same ledger record.
