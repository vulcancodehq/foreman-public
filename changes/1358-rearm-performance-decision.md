# feat(lanes): require current performance decisions before rearming

## What changed

Rearm and reconcile share performance classification and the read-only measurement resolver. Arming requires the latest trusted decision to match current inputs, including parameter versions and staging authority. Previously measured PRs need an explicit no-obligation decision when their last performance issue is removed.

An explicit `--performance-measured --pr` route admits eligible performance hand-backs without resuming the lane or spending an attempt. CLEAN PRs remain founder-only.

## Why

A green check can outlive a changed specification, declaration, measurement or revoked grant. Re-resolving at arming prevents stale decisions from authorizing auto-merge.

## Decisions

Compare canonical decisions except for their timestamps; reuse the existing resolver rather than duplicating measurement policy. Run all existing eligibility guards before collecting performance evidence, preserving skips and refusals without extra reads. Leave already armed PRs outside this check.
