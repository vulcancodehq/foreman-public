# feat(lanes): delegate bounded retries after host recovery

## What changed

A coordinator with retry-extension authority can retry a lineage at the host-failure limit after recording a host-recovery ruling matching its current host-failure count. Launch, resume and planning use the same credit. The ledger records delegated host retries, including those with automatic attempts left.

## Why

A recovered host should not require founder intervention while a coordinator has fresh authority and bounded retry credit. Host retries share the existing grant allowance or per-issue lineage cap and never refund past charges.
