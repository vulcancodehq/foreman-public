# fix(handover): list only active lanes and nest queue lists

## What changed

Show non-merged lanes and merged lanes whose issues remain open in handovers. Count historical merged lanes omitted from both Markdown and JSON output. Nest each Queue list under its label in Markdown.

## Why

Long lane histories crowded coordinator handovers, and flat Queue lists rendered at the same level as their labels.

## Decisions

Use snapshot issue openness to keep merged lanes awaiting verification, and retain all non-merged lanes regardless of issue state.
