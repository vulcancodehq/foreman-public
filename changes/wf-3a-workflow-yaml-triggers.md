# feat(contract): add zero-Tokio workflow YAML subset, trigger validator, and Tier 2 gate

## What changed

`foreman_contract::workflow_gate` decides whether a lane may commit a workflow file under a Tier 2 grant on a PR-only host. It accepts a strict YAML subset and only triggers that cannot run the file before merge. Tier 1 grants are refused for now, and nothing calls the gate yet.

## Why

Autonomous sessions need to publish workflow edits for founder review without running lane-authored definitions first. The rules come from [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

## Decisions

- Anchors, aliases and tags are found by parsing the file again with `&`, `*` and `!` masked. The two results match only when those characters are ordinary text, so shell scripts pass without a second YAML scanner.
- Unknown job and step keys are refused. Outside a mapping, `on` may name only `workflow_dispatch`.
