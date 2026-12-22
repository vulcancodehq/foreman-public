# feat(setup): generate and diagnose CI profiles

## What changed

Add optional contract-2 CI profiles, versioned local workflow generation and a doctor check for workflow structure and required check issuers. Preview is read-only; apply preserves modified and unmanaged files. PR-gated migration pins the Foreman App before removing a recognized hosted dispatcher.

Foreman declares main-gated CI while retaining its hand-maintained workflows. GitHub settings remain founder steps.

## Why

Repositories can adopt local PR validation and hosted main health with explicit lifecycle rules, repeatable setup and visible drift.

## Decisions

Keep contract 2 because the new key is optional and previously prohibited. Keep the config adoption in this PR under the founder decision; upgrade installed Foreman to this merge's release and confirm its version before coordinator verification.
