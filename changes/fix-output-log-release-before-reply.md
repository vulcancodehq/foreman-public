# fix(observability): release lane attempt log handle before replying to capture finish

## What changed

A lane log writer releases its attempt's log before it reports the generation's result. When it was the last writer of that attempt, the log file is closed by then. The same order holds when the writer panics. The log stays open while another generation of the attempt still writes to it.

## Why

The writer replied first and released the log afterwards. A caller that had just received the result of an attempt's only generation could still see the log as open, which made a test fail in CI and could make retention skip a finished log until its next sweep.

## Decisions

A generation that its writer does not finish by the deadline is still reported without waiting. Its log counts as open until the stalled writer stops, so retention does not remove a log that is still being written.
