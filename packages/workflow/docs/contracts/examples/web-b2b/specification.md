# Synthetic web/B2B: Team Schedule

## Vision
A small service team coordinates appointments in one tenant workspace. Team
members see their work; an administrator manages access. This is a synthetic
example and makes no claim about real customers.

## Release scope
`release-1`: tenant-scoped appointment creation, role-based administration,
and a separate human live check. Automated utilization reports are `later`.

## Requirements
| ID | Status | Release | Verifiable outcome |
|---|---|---|---|
| REQ-001 | active | release-1 | A member creates an appointment and sees it in their tenant only. |
| REQ-002 | active | release-1 | An administrator grants or removes member access; non-admins cannot do so. |
| REQ-003 | active | release-1 | A person verifies a live tenant with test accounts and records the result. |
| REQ-004 | active | later | Administrators view utilization reports. |

## Behavior examples
- REQ-001: A member creates a slot; another member in the same tenant sees
  it. A member of another tenant cannot retrieve it. Duplicate time slots
  return a visible conflict.
- REQ-002: A non-admin's role-change request is denied; after removal the
  former member cannot read appointments.
- REQ-003: A human checks the live tenant isolation and access change with
  separate accounts, recording failures for follow-up.

## Constraints
- Tenant identity scopes every appointment and membership query.
- Live account creation and environment operation require human authorization.
- Keyboard access and clear permission errors are required.

## Coverage
| Topic | Disposition | Reason or reference |
|---|---|---|
| Purpose and audience | decided | Small multi-role service team; vision. |
| Scope and economics | deferred | Reporting is REQ-004; pricing needs later research. |
| Experience | decided | Booking conflict and permission error in examples. |
| Behavior and domain | decided | REQ-001 and REQ-002. |
| Data and integrations | decided | Tenant-scoped data; no external calendar in release 1. |
| Quality and operations | decided | Access denial and live isolation check. |
| Delivery and learning | decided | REQ-003 is human work after implementation. |
| Platform-specific concerns | decided | Web keyboard and tenant administration constraints. |

## Evidence and assumptions
- `assumption`: One workspace per service team is sufficient; source:
  synthetic premise; no observed usage.
- `hypothesis`: A shared schedule reduces coordination errors; source:
  synthetic premise; no measured outcome.
- `fact`: Existing issue #42 in the placeholder repository is only a fictional
  fixture reference; source: example author, not a live tracker.

## Decisions
| ID | Date | Decider | Rationale | Requirements |
|---|---|---|---|---|
| D-001 | 2026-09-29 | example author | Tenant isolation and access changes form the first useful release. | REQ-001, REQ-002 |
| D-002 | 2026-09-29 | example author | Reports need usage data after launch. | REQ-004 |

## Open questions
No consequential release question remains in this synthetic example.

## Change history
- 2026-09-29: Synthetic initial version; D-001–D-002 and proposed keys
  `tenant-model`, `appointments`, `membership`, `live-check`.
