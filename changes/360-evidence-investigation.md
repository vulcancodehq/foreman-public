# feat(coordinator): resolve technical questions through bounded investigation

## What changed

Added the Foreman investigate skill, direct commands for both hosts, coordinator handoffs and a simulated investigation scenario with negative controls.

## Why

Technical questions should use pinned source, history and bounded evidence before requiring a founder turn. Product decisions keep their owner, and missing capabilities remain explicit.

## Decisions

Investigation returns evidence under the caller's scope and authority without GitHub writes or lane changes. Diagnostics are separate from post-merge acceptance. Simulated scenarios validate command delivery and grading; they do not measure model judgment.
