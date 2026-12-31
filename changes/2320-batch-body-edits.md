# feat(coordinator): skip re-confirmation for mechanical batch body edits

## What changed

`/foreman-file` applies body edits to issues it created in the current batch under the batch's existing authority when they only link returned issue numbers, insert interaction items already shown, or make mechanical lint repairs that preserve scope and every `Done when` item. A dry run and an unchanged re-read still come first. Scope changes, unnamed relations, new leaves, unnamed RFC paths and external edits still require confirmation, and issues that predate the batch stay untouched.

Draft paths no longer include backticked tokens that start with `@`, so sibling leaves that name the same scoped package do not trigger `sibling-leaves-unlinked`.

## Why

Filing an Epic asked the founder to confirm trivial edits to issues the same batch had just created, and lint treated scoped package names as shared repository paths.

## Decisions

- `foreman issue-write --body-file` already refuses unauthorized `Done when` changes, so no new flag is needed.
- The exclusion lives in the shared draft-path definition, so `synthetic-seed-unordered` and refinement overlap hints follow it too. The contract stays at version 2 because the change only narrows a warning.
