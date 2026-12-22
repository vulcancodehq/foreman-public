# Comment audit plan

## Scope

Pinned SHA, requested revision and paths; working-tree edits ignored. List exclusions and reasons. Working files: <temp directory>.

## Coverage

List gaps first, then complete slices and execution mode (read-only subagents and concurrency, or sequential fallback). Draw no conclusions about gap areas.

## Prioritized independent changes

1. Deletion-only changes: group by shared cause, representative `path:line#symbol` examples and surrounding evidence, expected reader benefit, uncertainty, repository tests and available comment check.
2. Refactors before deletion: smallest rename/extraction/type/assertion, affected symbols and callers, validation method, reader benefit and uncertainty. Keep each independently reviewable.

## Retained categories

Licences, public contracts, directives, external constraints and non-obvious rationale, with representative evidence.

## Investigate

Ambiguous comments retained pending specific evidence. State missing evidence and classification limits. Implementation and backlog publication require a separate request.
