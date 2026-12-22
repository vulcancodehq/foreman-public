# feat(workflow): preserve decision identities and delegation through backlog publication

## What changed

Planning emits manifest v2 with scoped question owners, source identities and founder delegation bounds. Publication validates those bounds against the specification, preserves decision gates and refuses forged answer evidence. Standalone and embedded stages share the same behavior.

## Why

The execution coordinator needs to distinguish an unresolved product decision from a human action and from a permitted implementation choice. Publication records intent; trusted runtime grants remain separate.

## Decisions

Keep v1 validation, receipts and publication markers unchanged for applied batches. Document explicit migration for specifications, unapplied manifests and legacy tracker questions. Exercise publication and real Foreman decision resolution offline for both package forms.
