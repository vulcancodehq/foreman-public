# feat(contract): separate main health and release policies with incident evidence

## What changed

Added issuer-aware default-branch health and opt-in publication policies, shared classification and bounded incident evidence across watch, status, queued admission, verify, handover and goal progress. Newer relevant successes establish recovery; PR-only or incomplete evidence cannot clear incidents.

## Why

PR merge gates, source health and publication readiness belong to separate lifecycles. Recovery consumers need stable evidence without private diagnostics.

## Decisions

Contract 2 and snapshot format 1 remain compatible through optional fields. Legacy health evaluates present merge checks excluding Pair review. Publication policy is opt-in; live configuration and the five-commit polling window are unchanged.
