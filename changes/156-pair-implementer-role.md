# feat(contract)!: derive lane harness, model and effort from Pair's implementer role

## What changed

Contract version 2 removes `implementer.harness`. Foreman reads Pair's implementer model and effort, derives the lane CLI, records those settings at launch, and uses the recorded settings on resume. Doctor reports the effective role and CLI. Init, schemas, fixtures, tests and setup guidance use version 2.

## Why

Pair's implementer role is the source of lane model and effort settings. The tracker config no longer needs a separate harness choice.

## Decisions

Migrate by setting `contract: 2`, deleting `implementer.harness`, and setting `implementer_model` in Pair config. An unset model uses Codex defaults. Existing ledger entries without a model or effort resume with their original CLI defaults.
