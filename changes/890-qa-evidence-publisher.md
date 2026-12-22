# feat(qa): publish verified private evidence for every verdict

## What changed

Add a protected QA publisher, publication receipt schema and private file-server delivery. Every QA outcome receives a stable PR report and a corresponding review, with immutable evidence folders and earlier-round history. Durable write intents and marker reconciliation prevent duplicate approvals after lost responses.

## Why

The founder needs retrievable comparisons, crops, recordings and capture diagnostics for every QA decision. The future gate needs verified publication evidence from GitHub.

## Decisions

Use the founder-selected private-network file server and account-only configuration. Serialize publication per PR, reconcile uncertain creates before retrying, and retry known comment edits by ID. Verify every served file before posting links. Private-network provisioning, audience validation and post-close cleanup remain operator/coordinator work.
