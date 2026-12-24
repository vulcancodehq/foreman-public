# chore(verification): retire the duplicated Tier 3 isolation suite

## What changed

`verification/impact-map.yaml` no longer lists or selects `negative-security-isolation`. Six Tier 3 suites remain, in the same order as before. No path or crate lost its last suite.

The `stock-negative-security-isolation` scenario of the offline macOS suite is unchanged.

## Why

The offline macOS suite makes the same checks: the socket and file probes, the Seatbelt write probes and the revoked lane capabilities, each from both lane accounts. It runs on every public `main` push and manual dispatch, and it gates `check` and `release`. The Tier 3 suite repeated those checks later, against a published candidate, and covered nothing that needs the real GitHub.

## Decisions

- `foreman-sandbox` takes the active suites from the impact map on `main`, and keeps the retired suite runnable for older maps. An unknown suite is still refused.
- A release dispatched with `allow_fallback_release=true` skips the offline macOS suite, and Tier 3 no longer repeats the isolation checks for it. Run the offline macOS suite before you authorize such a release.
