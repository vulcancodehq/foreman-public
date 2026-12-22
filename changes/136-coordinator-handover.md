# feat(handover): print the mechanical coordinator handover

## What changed

Added a read-only handover command with Markdown and JSON output for repository, checkout, lane and queue state. The coordinator skill calls it when the founder requests a handover.

## Why

A new coordinator session needs current mechanical state without someone reconstructing it by hand.

## Decisions

The command reads the configured checkout without fetching and includes only lane thread IDs, never private transcript or report paths.
