# refactor(contract): match verify, finding, resume and authority schemas to v2 output

## What changed

The `verify`, `finding`, `resume`, `founder-notice`, `founder-approval` and `issue-intake` definitions in `contract/schema/command-results.schema.json` now describe the JSON that Foreman emits. Each one rejects unknown properties.

The version 1 definitions that only those commands used are gone, including `AuthorityDecision`, `Incident` and `RecordedFinding`. The command reference no longer lists `budget.*` and `evidence.*` fields that `foreman resume` does not return.

## Why

These commands still had version 1 schemas, so their real output failed validation. End-to-end and daemon tests now validate that output against the schemas.

## Decisions

The output format stays at 2 because the emitted JSON is unchanged. `ResumeEvidence`, `resume-launcher` and `ArchivedArtefact` stay because `notify` still references them.
