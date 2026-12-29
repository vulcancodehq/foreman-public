# fix(pane-bridge): add dynamic coordinator reparenting and log hygiene

## What changed

- `foreman-pane-bridge` looks every 30 seconds at the parent of each `hc` pane of a running lane, review or assessment. If the coordinator terminal above it ended, or a newer interactive coordinator for the repository started, the bridge replaces the pane with one under the current coordinator.
- Reports of missing output show their reason and size, such as `[record_omitted: oversized_record, 120 KiB, 3 times]`. Consecutive reports of the same sort show as one. A reason that Foreman does not give is left out.
- Removing an `hc` terminal that vanishes at the same moment succeeds.
- A lasting failure to read the status, the lanes or the coordinator health is logged once, and again only after it changed or ended.
- The **Lane logs** section of `docs/commands.md` describes the 1 MiB inspection limit, intentional omissions and what stays withheld after a loss.

## Why

Herdr Desktop hides what is nested under an ended coordinator, so running lanes disappeared from view (#2185). Bursts of omitted records and a stopped daemon also flooded the panes and the log of the bridge.

## Decisions

- `hc` sets a parent only when a terminal starts, so a move replaces the pane. The old pane stays until the follower of the new one is connected, and for good if there is no new one. Lines shown before the move stay behind. Panes of ended work do not move, because a new pane would lack their output.
- A pane never moves with `--parent`. Without a live coordinator it moves only to an explicit `--hc-space`; otherwise it stays where it is.
