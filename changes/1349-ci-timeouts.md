# fix(ci): allow headroom for shared macOS runner slowdown

## What changed

Give the `foreman` matrix and `pair` CI jobs 30 minutes each and document the reason for those limits.

## Why

The host-wide slowdown recorded in #1349 D1 and #1341 exceeded the previous 20 and 15 minute limits. The new limits accommodate the observed slowdown without removing any check. Investigating what loads llm-box remains a founder step.
