# fix(pane-bridge): avoid re-sending StateUpdate to connected follower on successor open

## What changed

Opening a successor pane no longer re-sends the current state to the follower that is still connected. A new primary follower and a promoted successor still get the latest state before any queued lines.

## Why

The hub thread handles an open request asynchronously, while lines are queued at once. The connected follower could therefore get a duplicate state either before or after a new line, which made a hub test fail intermittently on Linux CI.
