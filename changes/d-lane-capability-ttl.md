# feat(lanes): raise default lane capability TTL and make it configurable

## What changed

Lane capabilities minted on launch and resume now default to four hours. The `lane_capability_ttl_secs` daemon setting accepts values from 60 seconds through 24 hours.

## Why

Multi-round lanes could outlive their one-hour capability and lose access to build slots and GitHub relay operations before completing.
