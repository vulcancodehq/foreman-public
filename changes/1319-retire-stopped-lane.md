# feat(lanes): retire stopped lanes for fresh refinement

## What changed

Add `foreman retire` with founder or delegated `recovery-followup` authority and a dry run. Retiring a stopped lane records its abandoned transition under the ledger lock and in the journal, preserves attempt lineage, and releases the issue for fresh refinement and launch. Reconcile skips abandoned lane outcome rulings.

## Why

A stopped lane previously kept its open issue running in the planner until someone edited the ledger by hand. A supported command applies the decision with the same locking and audit trail as other ledger changes.

## Decisions

Reuse the existing abandoned state and journal shape. Keep attempt budgets unchanged and refuse running lanes, closed issues, open closing PRs and missing authority.
