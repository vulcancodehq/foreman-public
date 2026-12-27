# refactor(isolation): simplify exit resolution inside write_tx and deduplicate store/gateway helpers

## What changed

- Resolve lane exit state, PR-only handoff notice vs fallback `lane-result` notice, withdrawn handoff notices, telemetry, and `LaneExited` event once from the live lane and pull rows inside `Store::commit_lane_exit`, removing `LaneTransition::ExitedBindingOpenPr`, `ExitHandoffCommit`, `reconcile_exit_event`, and `reconcile_exit_telemetry` (also fixing the R6 P2 inferred hand-back fallback message mismatch).
- Unify `Store::write_tx_with_events`, remove redundant `upsert_notice_settling_lanes`, deduplicate `store_issue_checked` into `store_issue_version_checked`, collapse `publish_body_checked` and `check_live_labels_exclusion` in `refine/edit.rs`, merge `OwnedWakeGuard` validation in `resume.rs`, use `persist_notice_if_absent` in `auto_arm.rs`, and gate `pr_check.is_disabled()` at entry boundaries.

## Why

Reduce multi-host isolation code footprint and eliminate the multi-pass exit reconciliation complexity introduced during review rounds R3–R6 without losing any safety or atomicity invariants.
