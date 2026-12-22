# feat(planner): track closure reviews for completed goals

## What changed

Completed scoped plans report whether closed targets still owe closure review, with durable coordinator Decisions carrying reviews and pointers. The coordinator reviews non-Epic goals using the Epic review procedure before reporting completion.

## Why

Milestone and multi-issue goals previously completed without comparing their combined delivery with filed intent.

## Decisions

Closed-state evidence is read online in an isolated budget scope; unavailable evidence remains visible without failing plan. Snapshots and the Epic closure gate remain unchanged.
