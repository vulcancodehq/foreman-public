# feat(coordinator): add zero-Tokio foreman-pane-bridge for hc and herdr visibility

## What changed

The native bundle has a new program, `foreman-pane-bridge`. It shows running lanes in read-only panes of `hc`, `herdr` or both, with their state and their log. It reads Foreman through the `foreman` command, or on an unattended host through `vps-observe`, where it also shows the last reported coordinator health.

## Why

Running, stalled and waiting lanes were visible only by polling the CLI, away from the terminals where other agents are watched.

## Decisions

- One reader for each event stream and lane log feeds every multiplexer through a bounded queue for each pane. A slow pane loses its oldest lines and says how many.
- The observer and the pane lifecycle are pure state machines. Inputs carry the time, so tests need no clock.
- State is saved before a pane is created. The nonce of a pane starts with a tag of its bridge, so terminals of a lost state file are still recognized in `hc`.
- `hc ls` leaves labels out of its JSON, so `hc get` confirms the owner of a terminal before every removal.
- `herdr` can give a pane identifier to another pane. The bridge also compares the terminal identifier before it reports to, types into or releases a pane.
- The follower replaces the shell of its `herdr` pane with `exec`, and `herdr` removes the pane when the follower ends. The bridge never calls `herdr pane close`, which has no condition and could close a shell that a human uses.
- Saved state belongs to one machine, session, source and repository filter.
- An event that names only the issue reaches a lane only if it is the one running attempt of that issue. Ended lanes match by pull request.
- `herdr pane run` types into a shell. Paths that a shell would split are refused.
- An active lane that disappears without an event ends only after two complete snapshots, as `ended, outcome unknown`, because `foreman lanes` lists active lanes only.
- A read ends when its program exits, not only when its pipes close. On macOS, a program started at the same moment can inherit those pipes and hold them open.
