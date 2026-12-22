# feat(pair): report pinned code and QA reviewer status

## What changed

Add the lane-side `status-qa` command and version 1 `qa-status` interface on both hosts. Report both roles, current-head findings, authenticated receipt verdicts and outstanding evidence from the review job and GitHub. Ship the schema and module through distribution and release.

## Why

Implementers need one pinned-head answer that exposes missing independent approval and QA findings without reading the QA account’s private files or waiting circularly on the aggregate gate.

## Decisions

Keep existing status and landing commands unchanged. Authenticate QA records with App ids from the protected helper’s ping and reject stale records as approvals. This read model does not start QA or repair work.
