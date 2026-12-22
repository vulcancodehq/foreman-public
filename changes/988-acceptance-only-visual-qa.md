# feat(visual): make acceptance-only PRs explicit under required QA

## What changed

Acceptance-only heads with intact evidence publish `action_required`, listing the acceptance inputs and required founder bypass. Pair readers, schemas and the CLI accept the non-passing result; the CLI exits 1. Mixed changes and degraded evidence keep failing. The command reference and enforcement guide require an explicit coordinator `visual-gate` invocation after Pair review succeeds, since automated runs hold unknown attestations at preview, and explain recording the founder bypass in the linked issue body with the head SHA.

## Why

Acceptance changes are evaluated against default-branch acceptance and need an explicit, auditable founder path under a required Visual QA check.

## Decisions

Require every changed file to be an acceptance input. Preserve generic unknown handling; Pair failure or pending takes precedence only on the new acceptance-only branch, as authorized in issue decision D1. No bypass authority, automatic merge path or ledger field is added.
