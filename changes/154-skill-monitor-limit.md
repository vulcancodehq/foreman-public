# docs(coordinator): state the 30-minute Monitor limit in the skill

## What changed

The coordinator skill now sets the Claude Code Monitor timeout to 1800000 milliseconds and states its 30-minute cap.

## Why

The previous instruction left the timeout value implicit, so coordinators could expect a longer Monitor and miss its expiry.
