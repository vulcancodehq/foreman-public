# feat(authority): delegate design PR approval through product-scoped grants

## What changed

Added the optional `design-approval` class with a 30-day expiry limit. Visual gate records exact-head design decisions on the product issue, arms squash auto-merge with the expected head, then publishes the passing Visual QA check. Arming honors repository pause, issue holds, auto-merge policy, competing design PRs and external disarm; refusals publish no passing gate. Rearm retains its design skip. Routine readiness reports design coverage as informational.

## Why

Founder-issued grants let an AFK coordinator land Pair-approved designs that block product work while preserving the founder path when no grant covers the product.

## Decisions

Reuse the existing delegation attestation shape with separate class-bound decision markers. Arm through the same authority-checked gate before its passing check, so snapshot check publishers do not authorize design merges. Routine actions and proposals stay unchanged. Keep Workflow publisher action lists and reference catalogues consistent with Foreman. The existing vocabulary checks pass at the base and fail after adding the new action, so their reference updates are required to fix a regression caused by this change.
