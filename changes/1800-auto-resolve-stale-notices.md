# fix(store): auto-acknowledge stale notices for already-closed issues and merged PRs

## What changed

Sync acknowledges notices linked directly to a closed issue or merged pull request whenever it receives that record. `foreman reconcile` omits those notices from its owed actions.

## Why

A notice recorded after the closure or merge was stored could stay open through subsequent syncs.

## Decisions

The store reuses the indexed acknowledgement updates in the same transaction as the tracker upsert.
