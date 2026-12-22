# fix(qa): publish delegated acceptance checks and arm covered PRs

## What changed

Foreman publishes the Visual QA check for Pair-approved acceptance-only PRs. Covered and validated changes can auto-arm. Design PRs use the linked product issue's design approval for both webhook arming and `foreman rearm`.

## Why

Acceptance-only PRs could stall after Pair approval even when an active grant or role covered the change.

## Decisions

The attestation records the authority identifier verbatim. Foreman validates the files at the PR head against the default-branch policy and publishes an action-required check when delegation is withheld.
