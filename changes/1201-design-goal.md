# feat(goal): include design blockers in selected goals

## What changed

Open design issues that block their selected open product issue join the effective goal as supporting prerequisites for every selector kind. Fresh goal resolution includes designs filed during a session without changing its selectors.

## Why

A product goal must be able to launch the design work that unblocks it without the founder widening the goal by hand.

## Decisions

Keep targets selected-only, preserve existing prerequisite order and exclusions, and add only the matching design issue without traversing its blockers. Design acceptance and authority gates are unchanged.
