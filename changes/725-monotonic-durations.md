# fix(diagnostic): measure durations with a monotonic clock

## What changed

Diagnostic step and run durations use a monotonic clock and round to integer milliseconds, including refused runs. PR checks persist valid durations when the wall clock steps backwards and complete without spending another attempt.

## Why

Wall-clock subtraction could produce negative durations and cause PR checks to reject their own records after publication began.

## Decisions

Keep wall-clock starts for cross-process progress and existing budget arithmetic. Keep the record schema, negative-duration validation and already-clamped sweep durations unchanged.
