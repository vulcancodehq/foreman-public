# feat(approval): request founder login steps through bounded mobile approvals

## What changed

Added persisted approval requests with bounded push retries, expiry, single-use authorization and exact-head required-status execution. Added coordinator AFK guidance and scenarios for trusted session replies and untrusted tracker text. Verification releases the approval lock, checkout preflight preserves unused authorization, status requests require configured PR verification, and used decided steps can be requested again.

## Why

Login-only steps need to reach the founder while away and keep unrelated work moving. The displayed command binds approval to one request and PR head.

## Decisions

Follow founder D1: reuse isolated verification without App publication and post through one narrow founder-login status endpoint. Host delivery and real founder execution are checked by the coordinator after merge.
