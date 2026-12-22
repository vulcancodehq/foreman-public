# refactor(issue-write): model IssueWriteRequest as one variant per mode

## What changed

`IssueWriteRequest` is now a union discriminated by `mode` (`append`, `migrate-question`, `close`, `reclassify`, `edit`, `create`, `create-unmanaged`). Closures carry a nested `closeMode` union, and appends carry a nested decision or question `entry`. `foreman issue-write` selects the mode from the flags present and parses only that mode's grammar, which replaces the single combined usage condition. The usage text, exit codes and `--json` results are unchanged.

## Why

The request had 35 optional fields checked by one 177-line condition, so every new mode or flag was threaded through one fragile shape.

## Decisions

- Founder-owned questions, ruled closures and reclassifications require an authority basis in the type. Evidence-only closures and other question owners cannot carry one.
- A whole-body edit is `replaceBody`, and only that edit can carry `expectRevision` and an incident pair. A create carries either `blockedBy` or a `prerequisite`, never both.
- The append idempotency marker keeps its identity fields, so markers already recorded in issue bodies still match.
