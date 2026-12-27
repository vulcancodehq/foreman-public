# feat(pane-bridge): render structured agent transcripts and live coordinator overview

## What changed

Mirrored panes show the JSON records of Claude and Codex as short styled lines: prose, tool calls, the start of their results, and how a turn ended. `vps-observe` formats these records itself and sends them as `display` lines in lane, review and Visual QA transcripts. Other output looks as before, apart from the color of `stderr` and metadata lines.

The pane of the coordinator prints its status and the tracked lanes, reviews and assessments when its terminal connects. After that, it prints status changes and the events of its repository.

## Why

Panes showed raw JSON that was cut in the middle of a record, and the pane of the coordinator stayed blank.

## Decisions

- `vps-observe` removes secrets from the whole record before it formats or cuts it. It ignores a `display` field in its input.
- Only the follower writes terminal styles, always around text that it made inert first.
- A record that only carries telemetry stays in the answer without text, so that positions and record counts stay exact.
- A coordinator pane that connects gets the current status instead of the lines that were queued for it, and only in the multiplexer that connected. Nothing is printed twice.
- Events that were missed while the bridge was away are not printed.
- A Claude `system` record of an unknown subtype shows its subtype in one line. JSON that only shares a `type` with an agent record shows as it is.
- A malformed record of a review or assessment shows as `record_suppressed`, so that it still counts.
