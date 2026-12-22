# refactor(config): add the shared host configuration crate

## What changed

Added host descriptors, role execution plans, a shared reviewer effort type, and layered Pair configuration with atomic `0600` writes. The roles reader uses the shared parser and IPC's trusted-file policy.

## Why

Pair and Foreman can use one configuration library without pulling Tokio into either CLI.

## Decisions

The model catalogue is exported through `foreman-host-config` using the existing protocol definitions. Pair opens `.pair.json` from the repository directory and checks owner and write permissions on user config files. Role plans use the reviewer effort type, while stored implementer and designer choices continue to support their full model-specific effort ranges.
