# fix(contract): keep lint findings in sync with the command-results schema

## What changed

The command-results schema now accepts `visual-companion-invalid`. Contract tests validate every fixture's lint JSON and require the schema to list each implemented lint rule exactly once.

## Why

Foreman already emits `visual-companion-invalid`, so schema validation rejected otherwise valid lint results.
