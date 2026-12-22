# feat(run): show live operation progress

## What changed

Human runs show bounded stderr progress from checkout and goal loading through coordinator verification, tool work, drafting/refinement, lane supervision, waiting, pause and shutdown. Interactive terminals animate one transient line with phase elapsed time, prioritizing a compact operation and clock before optional identifiers at narrow widths; redirected or unsupported terminals receive coalesced phase transitions. Durable logs remain readable. `--no-progress` retains summaries/errors, and JSON and dry-run output retain their existing format.

Deterministic regressions cover fake clocks/events/terminals, ongoing drafting, pause/resume, interleaved and partial logs, narrow/resized output, backpressure, bounded tracking, startup failure, completion, episode failures, timeout, SIGINT/SIGTERM and output suppression.

## Why

Episode summaries alone made an active coordinator appear hung. Progress exposes confirmed local execution without opening private transcripts or changing scheduling.

## Decisions

Use Node built-ins, ASCII fields and a four-frame-per-second disposable renderer. Project only fixed operation names and numeric session/issue identifiers from confirmed lifecycle/tool events. Claude delegation stays generic. Drafting does not inherit an issue identifier from a prior refine call because their association cannot be established from tool lifecycle alone. No polling, model requests, permission changes or failure reclassification.

Validation includes a synthetic PTY smoke check through the CLI with injected tracker/session events, ongoing drafting, interleaved durable stdout/stderr logs, a resize from 80 to 18 columns, and SIGTERM cleanup (exit 0). No real tracker or paid model is used; synthetic host events do not prove every host version emits the same fine-grained activity.

Pair round 1 identified that simple right truncation hid the operation and clock at 18 columns. The correction reserves their space before optional identifiers; the fake-terminal regression asserts `Drafting 02:14` remains visible at that width.
