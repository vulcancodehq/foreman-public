# Synthetic mobile: Pocket Log

## Vision
A person can record short private observations during a disconnected trip and
review them later. An optional in-app purchase funds continued maintenance.
This is a synthetic example, not a real product or customer claim.

## Release scope
`release-1`: local offline entry, durable local review, an optional purchase
flow, and human store submission. Cloud sharing is `later` and has no issue here.

## Requirements
| ID | Status | Release | Verifiable outcome |
|---|---|---|---|
| REQ-001 | active | release-1 | Save a text observation without a network and see it after restarting. |
| REQ-002 | active | release-1 | Offer an optional purchase, and restore an entitlement on reinstall. |
| REQ-003 | active | release-1 | A person submits the reviewed build to a store and records the result. |
| REQ-004 | active | later | Share selected entries between devices. |
| REQ-005 | withdrawn | later | Public profiles; withdrawn because private use is the chosen direction. |

## Behavior examples
- REQ-001: In airplane mode, save “Trailhead”; reopen the app and find it.
  If storage fails, show an error and keep the draft visible.
- REQ-002: Decline the purchase and continue logging. After a completed
  purchase, reinstall and restore the entitlement; a store error is retryable.
- REQ-003: The submitter records the store review outcome and any rejection.

## Constraints
- Entries stay on device in release 1; no cloud account or analytics.
- Accessibility labels and readable text are required for entry and purchase.
- Store policy and pricing must be verified against the actual target storefront.

## Coverage
| Topic | Disposition | Reason or reference |
|---|---|---|
| Purpose and audience | decided | Private observations for an individual; vision. |
| Scope and economics | unresolved | Q-001 determines purchase offer wording and price. |
| Experience | decided | Entry, review, offline error and restore in behavior examples. |
| Behavior and domain | decided | REQ-001 and REQ-002. |
| Data and integrations | decided | Local store; purchase uses platform store. |
| Quality and operations | decided | Persistence after restart; visible failure and restore. |
| Delivery and learning | decided | REQ-003 is separate human submission. |
| Platform-specific concerns | unresolved | Q-001 and actual storefront verification. |

## Evidence and assumptions
- `assumption`: A local-only first release meets the intended private use;
  source: synthetic product premise; no user study.
- `hypothesis`: Some users will pay for maintenance; source: synthetic premise;
  no willingness-to-pay evidence.
- `fact`: This fixture has no real customer or store account; source: its
  construction; it supports no market validation.

## Decisions
| ID | Date | Decider | Rationale | Requirements |
|---|---|---|---|---|
| D-001 | 2026-09-29 | example author | Offline local capture is the smallest coherent core. | REQ-001 |
| D-002 | 2026-09-29 | example author | Sharing would require a new privacy and sync design. | REQ-004 |
| D-003 | 2026-09-29 | example author | Public profiles contradict private use; withdraw them. | REQ-005 |

## Open questions
| ID | Affected requirements | Consequential | Owner | Options and recommendation |
|---|---|---|---|---|
| Q-001 | REQ-002 | yes | founder | Choose purchase offer and price after storefront research; defer the purchase item until answered. |

## Change history
- 2026-09-29: Synthetic initial version; D-001–D-003, Q-001, and proposed
  issue keys `local-storage`, `offline-log`, `purchase`, `store-submission`.
- 2026-12-07: Split Q-001's owner into the Owner column; IDs unchanged.
