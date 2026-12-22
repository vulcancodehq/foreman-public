# fix(entry): read Claude skill routes by path

## What changed

The entry reads a skill route's returned path and follows its workflow. Claude uses the Skill tool only for plugin routes. The routes reference clarifies that `invoke` is a founder-facing spelling.

A scripted Claude coordinate scenario and entry grader reject Skill tool calls for skill routes and require a successful path read before handoff.

## Why

Claude refuses model invocation of explicit-only skills, so starting the coordinator through the Skill tool stopped the entry handoff.

## Decisions

Keep explicit-only rendering and direct coordinator invocation unchanged. Simulated evidence verifies guidance and grading, not live model adherence.
