# feat(pair): support Codex models for Visual QA review

## What changed

Visual QA accepts supported Codex reviewer models alongside Claude opus and sonnet. Codex receives staged images and a typed structured-output schema, receives JSON inline with file-reading and external tools disabled, runs with read-only sandboxing and its QA account login, and records its model and credential provenance. Passing Codex reports publish approval and satisfy the Visual QA gate.

## Why

The founder can switch Visual QA away from Claude when its usage allowance runs out, using the existing account and machine role configuration.

## Decisions

Reuse Pair's model table and effort validation. Keep Claude authentication unchanged, refuse unsupported models and mismatches, and retain compatibility with stored Claude reports. Live QA-account login is a founder provisioning step.
