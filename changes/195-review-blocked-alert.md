# feat(watch): alert when an exited lane's armed PR is blocked by review

## What changed

Status reports a `review-blocked` alert and watch emits a `review-blocked` event for an exited lane with an armed PR blocked by review on its current head. The coordinator routes the event through its stuck-lane ladder.

## Why

An exited lane can leave auto-merge armed after review fails, so waiting for a merge leaves the lane stuck.

## Decisions

The alert and event are derived from each GitHub poll. Lane outcomes and the ledger's outcome values remain unchanged.
