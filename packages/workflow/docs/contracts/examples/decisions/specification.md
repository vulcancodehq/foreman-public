# Synthetic decision product

## Vision
A small app with an optional offer and recoverable storage.

## Release scope
release-1: offer and storage. Later: sync.

## Requirements

| ID | Status | Release | Verifiable outcome |
| --- | --- | --- | --- |
| REQ-001 | active | release-1 | Declining the offer preserves access; storage retries preserve the draft. |
| REQ-002 | active | release-1 | A person records the store submission result. |

## Behavior examples
REQ-001: decline and continue; failed save retries without losing a draft.
REQ-002: record a submission result or rejection.

## Constraints
Founder: no publication or spend without a separate action.

## Coverage
All eight topics reviewed; this synthetic fixture covers decision transport only.

## Evidence and assumptions
Assumption: a hand-written fixture represents planning output, not model behavior.

## Decisions

| ID | Date | Decider | Rationale | Requirements |
| --- | --- | --- | --- | --- |
| D-001 | 2026-10-15 | founder | Keep launch separate. | REQ-002 |
| D-002 | 2026-10-15 | founder | Delegates: implementation-choice. Choose storage internals within the offline requirement; grants no runtime authority. Create a Foreman grant separately. | REQ-001 |

## Open questions

| ID | Affected requirements | Consequential | Owner | Options and recommendation |
| --- | --- | --- | --- | --- |
| Q-001 | REQ-001 | yes | founder | Choose the offer terms; compare free and optional offers. |
| Q-002 | REQ-001 | yes | coordinator (within D-002) | Choose storage internals; prefer the smaller option after tests. |

## Change history
2026-10-15: synthetic initial specification; Q-001, Q-002 and D-002 preserve scoped intent.
