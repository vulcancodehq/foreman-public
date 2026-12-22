# fix(testing): select inventory tests for skill and package changes

## What changed

`pnpm test:changed` selects the coordinator enforcer, skill and skill-prose inventory tests for changes under `skills/`, and the workspace inventory test for changes under `packages/pair/` or `packages/workflow/`. The inventory triggers include additions, edits and deletions. A pure selection function supplies the path-triggered checks, and the contributor guidance describes the selection.

## Why

Skill and package changes could pass the pre-push checks while breaking inventory checks on main. Selecting those checks by path catches these failures before merge without adding them to every branch's invariant checks.
