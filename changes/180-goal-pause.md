# feat(planner): pause a goal with foreman: paused on its parent issue

## What changed

Goal pauses withhold descendant launches and refinement, appear in plan, status and handover, and emit watch transitions.

## Why

A founder's pause on one goal must be visible to every coordinator session without pausing other work.

## Decisions

Reuse the repository pause label on parent issues and follow only open native parent chains.
