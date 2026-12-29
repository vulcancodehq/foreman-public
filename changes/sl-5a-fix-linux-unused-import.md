# fix(test): gate ProvisionStages import on macOS in workspace_access.rs

## What changed

The `workspace_access` integration test imports `ProvisionStages` only on macOS.

## Why

Only the macOS snapshot fixture uses the type, so Linux Clippy rejected the import as unused.
