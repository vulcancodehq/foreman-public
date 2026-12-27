# refactor(isolation): share fail-closed armed-PR scope and label exclusion policy

## What changed

- Extract `decode_closing_issues_connection` and `armed_pull_linked_issues` into `foreman-contract::pr_attention` and reuse them across both `foremand` and `foreman-coordinatord`, eliminating duplicate fail-closed armed-PR scope checks and GraphQL closing-link structs.
- Unify `default_exclude_labels` evaluation in `foremand` into a single-pass `LabelExclusionPolicy`, removing repeated goal AST walks and `excluded_snapshot_issue_numbers`.
- Deduplicate config label validation (`validate_label_list`) and `repo_labels_for` in `foremand/src/config/mod.rs`.

## Why

Part 2 of 3 atomic refactors reducing the multi-host isolation code footprint from PR #2097 and keeping `foremand` and `foreman-coordinatord` fail-closed semantics in lockstep.
