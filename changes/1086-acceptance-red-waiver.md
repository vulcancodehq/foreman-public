# fix(pair): waive red commits for acceptance-only PRs

## What changed

Pair merge-plan waives bug and feature red-commit requirements when a trusted current Foreman attestation classifies the head as unknown with an `acceptance_only:` reason. It reports `red commit waived:` when the waiver applies. QA status exposes the attestation fact as `acceptance_only`.

## Why

Acceptance-only changes contain no executable code for a test-only red commit to precede. Requiring one blocked their merge workflow even when their declared visual evidence was available.

## Decisions

Reuse the existing classification evaluation without another GitHub read or path classifier. Stale, missing and untrusted attestations retain the existing rule; approval, Screens and Visual QA gates still apply. The QA status schema includes the new boolean to keep emitted status valid.
