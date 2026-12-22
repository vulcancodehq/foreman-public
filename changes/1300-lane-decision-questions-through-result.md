# fix(lanes): hand decision questions through lane results

## What changed

Lane results accept structured decision questions. Foreman validates and stores them locally, and reconcile proposes append-only issue-write actions with stdin text. Founder-owned questions require coordinator authority classification. Standalone Pair keeps its direct issue-body workflow.

## Why

Lanes cannot write tracker issues through the credential relay. Returning structured questions preserves the request for coordinator execution without granting lanes tracker access.

## Decisions

Keep issue-write and the credential boundary unchanged. Add optional result, ledger and reconcile fields without a format version bump. Retain questions locally while omitting them from lanes and handover output.

Confirmed closing merges settle retained questions, and removing a lane prunes its question rows. Rendered lane text neutralizes Foreman markers. Duplicate checks ignore trailing machine metadata and recognize the existing coordinator-owned fallback for covered founder questions.
