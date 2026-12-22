# fix(run): validate scoped coordinator issue edits as one operation

## What changed

Scoped Claude sessions deny direct issue edits and route them through `foreman issue-edit`, which accepts exactly one selected issue, literal stdin bodies, decision/human gates and native relation flags. It rejects extra targets, repository overrides, duplicate flags and unsafe input before any write, and supports a read-only dry run. Codex validates the same command route.

## Why

GitHub's issue-edit command accepts multiple issue numbers. A Claude permission prefix naming a selected issue could therefore also admit an unselected issue later in its arguments.

## Decisions

Keep whole-operation validation in Foreman code and preserve existing App-token routing. Unrestricted issue-edit permissions and repository-wide safety actions retain their behavior.
