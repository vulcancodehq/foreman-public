# feat(visual): preview reference recaptures from pinned default revisions

## What changed

Added optional `visual-recapture` previews with full private before/after captures, deterministic PNG differences and a highlighted comparison. Verified missing states report `unreachable`; tool and evidence failures remain blocked or held. References and QA ledger records are never replaced or written.

## Why

The coordinator can inspect stale-reference proposals and incidental drift before an acceptance-only update, or link a scoped Decision and post-merge recapture when the default branch cannot render the state.

## Decisions

Every changed region is shown beside the declared acceptance details; attribution and disposition remain coordinator judgement under existing authority. PNG comparison uses Node built-ins and bounds decoded image allocations.
