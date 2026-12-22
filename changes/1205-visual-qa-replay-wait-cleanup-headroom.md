# fix(pair): reserve replay cleanup time before waits expire

## What changed

Visual QA waits leave a cleanup reserve of 60 seconds, capped at one quarter of the session budget. Browser close can use the reserve to finalise recordings, preserving the original wait timeout and cleanup status `done` after a long capture.

## Why

A failing merge-base wait could spend the full session budget, then exceed the five-second recording close budget and replace its timeout with `cleanup_failed`.

## Decisions

Apply the reserve independently of recording settings at both runner and browser-driver deadlines. Keep the recipe cleanup bound at five seconds so the larger browser close budget fits within the diagnostic cleanup grace. Synthetic browser timing proves the budget allocation; real Chromium finalisation timing remains for coordinator validation after release installation.
