# fix(visual): suppress review-only QA retries while Pair is pending

## What changed

Visual QA holds with the Pair pending reason ignore review-set changes while the Pair review check is absent or pending. Pair check transitions and new heads still retry. After Pair review completes, these holds retain fingerprint-driven retries so later QA publication can resolve them.

## Why

Review updates during an unfinished Pair review repeatedly launched QA runs that returned the same pending hold, consuming QA slots and GitHub requests.

## Decisions

Follow issue #1156 decision D1: restrict suppression to unfinished Pair review and preserve acceptance-only retry behavior, existing limits and serialized formats. Reuse the in-memory Pair state tracking, including its restart baseline.
