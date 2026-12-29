# feat(refine): add pinned-tree path verification, workflow pushability, and preflight diagnostics

## What changed

- `refine --apply` and its dry run check `touches` and `reads` paths in the default-branch commit that becomes `lane.base`. An absent path refuses the draft as `lane-path-missing`.
- A `` New file: `<path>` `` bullet in `## Choices made` declares a `touches` file that the lane creates.
- Apply warns about anchors it cannot locate, `.github/workflows/` touches, non-empty `## Production effects`, and commands listed in the new optional `lanes.unsupported_commands`.

## Why

A mistyped path, a workflow file that no lane can push, or a command that the sandbox blocks surfaced only after a lane had started.

## Decisions

- Only a path proven absent refuses a draft. An unreadable tree and an unlocated anchor warn, because the symbol scanner parses only JavaScript, TypeScript and Markdown.
- New files stay in `touches`, so overlap planning still sees them.
- `lanes.unsupported_commands` is optional, so the contract stays at version 2.
