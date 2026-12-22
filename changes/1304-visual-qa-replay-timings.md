# perf(visual): record replay phases and copy seed files concurrently

## What changed

Visual QA records replay setup, capture, expired-wait and cleanup timings, alongside diagnostic checkout, seed copy and total durations. Unavailable base captures retain their available timings in fallback rounds. Verified seed files copy with concurrency bounded at eight while every replay keeps its own checkout and seed.

## Why

Phase records expose slow replay costs without reading diagnostic directories. Bounded seed copying reduces serial overhead while retaining the current isolation and degraded-baseline behavior.

## Decisions

Update the installed qa_replay.pair and QA Pair copies with the matching closed manifest schema. The coordinator measures the first live five-scenario run after merge against the 15-minute target and files a follow-up if needed; this lane has no reference runner or diagnostic account.
