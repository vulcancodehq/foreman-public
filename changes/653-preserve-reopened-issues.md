# fix(reconcile): preserve issues reopened after a verified merge

## What changed

Reconciliation reads the latest GitHub reopening event and suppresses issue closure when it follows the matched merge. Issues left open after verification still receive their owed closure, including when an earlier reopening preceded the merge. Missing or malformed reopening evidence fails the read.

## Why

A verified lane's old merge evidence previously closed reopened work again on each coordinator wake, preventing renewed admission.

## Decisions

Keep reopening history in GitHub and pass an optional map through reconciliation. Only closure uses the new comparison; verification and judgement retain their existing rules.
