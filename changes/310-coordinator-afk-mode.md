# feat(coordinator): decide or park instead of asking in --afk sessions

## What changed

Added a session-only `--afk` flag, reversible in-scope decision and founder-call parking rules, watch failure handling, compaction recovery and an AFK decision list in handovers. Documented invocation and covered the guidance with tests.

## Why

An unattended coordinator must keep unblocked work moving without waiting for interactive answers. Founder-only calls remain gated on their affected issues.

## Decisions

Followed #310’s founder decision: product and business choices park, and known watch exits get one restart. Under AFK mode, no coordinator decision (including mechanical rulings) answers an existing open founder question or authorize founder credential writes.
