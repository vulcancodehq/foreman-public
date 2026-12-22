# Synthetic contract examples

All repositories under `synthetic-example/`, including issue #42, are
placeholders. These examples are not real tracker data and **must never be
applied**. The valid [mobile](mobile/specification.md) and
[web/B2B](web-b2b/specification.md) specifications pair with adjacent
`manifest.json` files. Their source revisions are SHA-256 hashes of the exact
specification bytes because this synthetic planning home has no independent
Git revision. The preview helper checks the declared source revision.

The [offline preview helper](../../../skills/publish-backlog/SKILL.md) and its
Node tests now exercise these fixtures against synthetic tracker snapshots.
The results remain contract examples, not live tracker validation.

## Expected valid results and manual requirement trace

Both valid manifests are expected to pass intent validation when their stated
source revision and a compatible synthetic tracker are supplied. The web
existing-issue blocker requires synthetic issue #42 to exist in the same target
repository. The `Done when` excerpts below are manual acceptance traces, not
executed tests.

| Example | Requirement | Item key           | Verifying `Done when` line or disposition                                                                         |
| ------- | ----------- | ------------------ | ----------------------------------------------------------------------------------------------------------------- |
| Mobile  | REQ-001     | `offline-log`      | “In airplane mode, saving Trailhead and restarting shows the entry”; failed save keeps the draft.                 |
| Mobile  | REQ-002     | `purchase`         | Decline without losing logging; restore entitlement after reinstall and retry store errors. Q-001 gates the item. |
| Mobile  | REQ-003     | `store-submission` | A person submits and records the store review result or rejection.                                                |
| Mobile  | REQ-004     | —                  | `later`; deliberately no release-1 item.                                                                          |
| Mobile  | REQ-005     | —                  | `withdrawn`; D-003 records the reason.                                                                            |
| Web/B2B | REQ-001     | `appointments`     | Same-tenant member sees a created slot; other tenant cannot retrieve it; duplicate slots show a conflict.         |
| Web/B2B | REQ-002     | `membership`       | Admin grants/removes access; non-admin is denied; removed member cannot read appointments.                        |
| Web/B2B | REQ-003     | `live-check`       | A person records live isolation and access-change results, including failures.                                    |
| Web/B2B | REQ-004     | —                  | `later`; deliberately no release-1 item.                                                                          |

The `local-storage` and `tenant-model` items have empty requirement lists with
explicit enabling rationales and independently verifiable acceptance. Each
release Epic groups its children without claiming direct requirement coverage.
The mobile purchase gate preserves the unanswered product choice; no price or
store policy is invented. The web live check is human work, has a date gate and
blocks on synthetic existing issue #42. Before real use, a planner must verify
that #42 exists and is the intended prerequisite, research actual platform
requirements, and resolve Q-001 before dispatching the purchase work. These are
declared limits, not silent coverage gaps. No release-1 requirement lacked an
acceptance line in this manual trace.

## Expected invalid results

Each case is a patch of the valid mobile manifest that introduces one intended
defect; the preview tests apply it and expect the documented path. Paths point
to the offending JSON value; `items` indexes start at zero. All are
**expected: reject** in the offline preview.

| Case                   | Offending path                 | Rule violated                                                                                             | Expected |
| ---------------------- | ------------------------------ | --------------------------------------------------------------------------------------------------------- | -------- |
| `duplicate-item-key`   | `items[3].key`                 | Duplicate item key `offline-log` within the batch.                                                        | reject   |
| `unresolved-reference` | `items[2].blocked_by[0].key`   | No batch item named `missing-storage`.                                                                    | reject   |
| `existing-parent`      | `items[2].parent`              | Parent must be a batch key; existing issue objects are forbidden.                                         | reject   |
| `dependency-cycle`     | `items[1].blocked_by[0].key`   | `local-storage` and `offline-log` block one another.                                                      | reject   |
| `spec-ready-label`     | `items[2].labels[2]`           | Proposed work cannot carry `spec: ready`.                                                                 | reject   |
| `lane-block`           | `items[2].body` (`## Foreman`) | Proposed work cannot contain lane fields.                                                                 | reject   |
| `ungated-question`     | `items[3].labels`              | Q-001 affects REQ-002, but the purchase item lacks `needs: decision` and has no question-bearing blocker. | reject   |
| `unknown-version`      | `version`                      | Only version 2 is supported.                                                                              | reject   |

JSON object property duplication is not the duplicate-key test: ordinary
`JSON.parse` collapses duplicate properties. The case instead gives two item
objects the same `key` value.

Valid: [decisions](decisions/manifest.json) and its paired specification add delegation intent. REQ-001 maps to offer (decline and retry checks), Q1 founder and Q2 coordinator within D-002; REQ-002 maps to human store submission. All valid examples are manifest version 2: the mobile purchase item hosts founder-owned Q-001 under an identified heading, and web/B2B declares no questions or delegations.

Additional invalid cases (patches of the decisions manifest):

| Case                    | Offending path            | Rule                                      |
| ----------------------- | ------------------------- | ----------------------------------------- |
| `unidentified-question` | items[1].body             | No legacy questions in v2                 |
| `owner-mismatch`        | items[1].body             | Owner must match                          |
| `reserved-delegation`   | delegations[0].actions[0] | Product is reserved for the founder       |
| `forged-answer`         | items[1].body             | No answer links or forged decide evidence |
