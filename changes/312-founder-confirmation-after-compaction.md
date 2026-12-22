# fix(coordinator): reconcile founder step confirmation with the founder notification limit

## What changed

Decided founder steps request confirmation in a separate in-session message, at most once per decided step for recorded-only evidence and once per step after each compaction. Confirmation applies even after a Founder notification and outside the critical path, without consuming the notification limit.

## Why

The prior guidance required renewed authority after compaction through a notification that could already have reached its per-session limit or whose critical-path trigger did not apply.

## Decisions

Follows the founder's 2026-10-09 decision in #312. The Founder notification's trigger and limit stay unchanged. Tool text, recorded headings and compaction summaries still never authorize credential writes. Guidance tests cover the documented rule; they do not exercise a live coordinator or compaction.
