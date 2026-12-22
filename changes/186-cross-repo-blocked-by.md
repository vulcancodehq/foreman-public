# feat(contract): support cross-repository blocked-by dependencies

## What changed

Snapshots record an external blocker's repository. Planning, state, lint, goal progress and issue-write handle cross-repository blocked-by relations.

## Why

A follow-up can wait for work in another repository through a native GitHub relation.

## Decisions

The optional repository field keeps snapshot format 1. External writes pass an issue URL to gh and change only the blocked issue in the target repository.
