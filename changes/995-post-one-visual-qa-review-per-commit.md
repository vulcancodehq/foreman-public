# feat(pair)!: post one human-first Visual QA review per commit

## What changed

Publish once after all screens are assessed, editing the authenticated head review on reruns and retiring it when the aggregate event changes. Fold exact rounds, findings, crop regions and evidence links into review markers consumed by status, landing and the gate. Select the latest version 2 round by marker order, including batches whose receipts share a timestamp. Preflight the complete marker-bearing body before GitHub writes, exclude obsolete scenario identities from the active review, and encode marker strings without changing decoded data. Keep per-round receipts and version 1 compatibility, and store the fingerprint after publication.

## Why

Per-round reviews overwhelmed human readers and hid findings from all but the newest scenario. QA publication also changed watch inputs and triggered redundant launches.

## Decisions

The protected helper accepts round identifiers only. Coverage and diagnostics remain in private reports. The founder deploys the released Pair helpers to the protected QA installation; this lane does not deploy them.
