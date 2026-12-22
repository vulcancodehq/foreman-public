# feat(visual): delegate repeated QA tool-failure overrides

## What changed

Add `visual-qa-override` authority and `visual-gate --override tool-failure --bug <ref>`. Eligible UI heads record a closing-issue decision and carry a head-and-policy-bound override to the protected Pair QA gate. Dry runs report eligibility without writes. Pair review, reviewer approval, issue holds and failing QA evidence remain enforced.

## Why

A coordinator with authority can resolve repeated failures attributable to QA tooling without a founder bypass. The open tool Bug and authority receipt make the decision auditable.

## Decisions

Follow founder D1: cleanup failures and pre-existing findings remain refused pending #1288. Only the four documented tooling reasons qualify. The founder updates the trusted QA copy after release before the first live override.
