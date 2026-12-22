# feat(authority): delegate main revert choices with re-landing evidence

## What changed

Add the main-revert authority class and decide --reland. Delegated revert decisions require a marked open incident and an open non-incident re-landing issue natively blocked by it. Decisions retain a separate Reland evidence line and an identity including that issue.

## Why

A coordinator with full delegation can choose a revert to restore main while preserving the reverted work for a later landing. Founder decisions and repair PR check protections remain in place.

## Decisions

Use the existing authority, role, decision and ruling notice paths. Reject incomplete evidence, keep existing marker identities unchanged, and reconcile recorded retries even after the re-landing issue closes.
