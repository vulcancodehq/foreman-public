# feat(cli): auto-resolve issue targets to Epics or single issues

## What changed

- `bootstrap`, `plan`, `reconcile`, `refine`, `handover`, `recovery-prompt`, `launch` and `resume` accept a repeatable `--target <ISSUE>`. An Epic or an issue with open sub-issues resolves to `--under`, and any other open issue to `--issue`. Several targets form a union.
- `bootstrap` reports the result in the optional `resolved_targets` field when `--target` or a bare issue was passed.
- `/foreman coordinate` hands plain issue references off as `--target`, and the coordinator reports and carries the resolved scope.

## Why

Naming an Epic as "issue 2128" scoped the coordinator to the container itself instead of its descendants.

## Decisions

- A target that is not an open work issue or fails lint exits 2 and asks for `--under` or `--issue`.
- Explicit `--issue` and `--under` keep their meaning and cannot be combined with `--target`.
