# feat(visual): delegate acceptance-only Visual QA through a scoped grant

## What changed

Added the grantable `acceptance-change` authority action. On an acceptance-only PR covered by a live grant for its single closing issue, `foreman visual-gate` records the decision and its Authority line in the issue, publishes the attestation with a `{grant, revision, decision_id}` delegation, and the Pair QA gate concludes `success` once Pair review succeeds. Pair `qa-status` treats the matching current-head gate success as satisfied so the lane arms instead of handing back. Uncovered, mixed, degraded, unreplayable-pin and stale-head cases keep the existing failure, pending and `action_required` outcomes.

## Why

Acceptance-only PRs, including recipe and scenario pairs, previously needed a founder ruleset bypass for every merge because `action_required` can never satisfy the required `Visual QA` check. The delegation lets the founder grant that acceptance once, while Pair review, the exact head and intact evidence remain mandatory.

## Decisions

Followed issue #1070: the grant is evaluated only in `foreman visual-gate`, the Foreman App attestation carries the delegation, an older QA Pair copy fails closed on the unknown field, unreplayable `recipe.revision` pins are never delegated, and a rerun for the same head reuses the recorded decision.
