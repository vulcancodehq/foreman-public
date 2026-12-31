# test(macos-e2e): cover refinement reader, pane-bridge, and base-tree pruning

## What changed

- `foreman refine pass-state` runs beside a real pending `foreman events` reader. A second reader and a cursor that goes back are refused, and a second event on the same live stream advances the cursor without losing the reserved issue.
- `foreman-pane-bridge` mirrors a live lane, review and Visual QA assessment into the panes of a stub `hc`, and ends with 0 on SIGTERM.
- `foreman-diagd` holds four new base trees and keeps the three newest after a restart.

## Why

These steps need the installed programs and live sockets, which the Rust tests replace with fakes.

## Decisions

- The fake GitHub holds its answers until the bridge shows the review and the assessment, because the bridge opens panes only for work that still runs.
- The pruning step restarts `foreman-diagd` instead of waiting a minute for its maintenance, and once before the builds to keep that maintenance away.
