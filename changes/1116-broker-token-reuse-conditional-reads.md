# feat(github): reuse broker tokens and conditionally read snapshot files

## What changed

The broker caches ready lane and QA installation tokens privately until ten minutes before expiry. Reviewer tokens still mint per request. Doctor probes the cache directory for lane access.

Snapshot file, ruleset and branch-protection REST reads send stored ETags and reuse cached bodies on 304, retaining existing App and operator routing. The process cache holds at most 200 entries and 32 MiB of bodies.

## Why

Repeated wrapper requests and unchanged snapshots were spending GitHub budget on new tokens, readiness reads and unchanged files. Cache hits avoid those costs while keeping repository and permission scopes.

## Decisions

Token files use atomic private writes after readiness and best-effort fallback to minting. Concurrent misses may both mint. ETag entries stay in memory and key on path with query; files pinned to a new main SHA miss. Live budget comparison remains a coordinator check after merge.
