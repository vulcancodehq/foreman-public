# feat(supervision): arm and park implementer lanes after Pair approval

## What changed

Foreman evaluates the current-head merge plan after Pair review or required checks pass. It arms eligible PRs with the repository's merge method and parks the implementer lane once GitHub confirms arming.

## Why

Review completion can hand control back to the daemon without waiting for another implementer model turn.

## Decisions

The verification path shares repository gates with `foreman rearm`. Parking retries for the same attempt and PR succeed without a second event.
