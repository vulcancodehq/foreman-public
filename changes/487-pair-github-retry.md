# fix(pair): retry transient GitHub network failures safely

## What changed

Pair retries transient GitHub network errors up to four attempts with exponential backoff. Unsafe writes retry only on connect-phase failures; ambiguous failures report why no retry was attempted. HTTP errors retain their existing behavior.

## Why

A brief connection drop should not stop a review or require a lane resume. Repeating a submitted review or comment must never duplicate a GitHub write.
