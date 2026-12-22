# fix(entry): resolve coordinate scope before confirmation

## What changed

Exact route spellings no longer remain as unconsumed requests after flags are extracted. Coordinate entry translates founder-stated plain language scope and availability and confirms the exact handoff arguments once. Missing scope asks for scope before handoff.

## Why

Resolved requests were prompting for confirmation of raw text without their intended selectors or availability. Parser tests and synthetic scenario graders enforce the entry boundaries.
