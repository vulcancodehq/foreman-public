# docs(rfcs): add RFC for Tier 3 E2E self-healing and dual-view catalog cache

## What changed

Added the settled RFC `docs/rfcs/2027-01-02-tier3-e2e-autofix-and-catalog-cache.md` and indexed it under `## RFCs` in `docs/README.md`.

## Why

Records the verified dual-view `RepoCatalogCache` fix for periodic `invalid goal: unknown native issue type Bug` warnings and the settled Tier 3 autonomous E2E self-healing rollout plan before filing downstream implementation issues.

## Decisions

- Selected automated split-job macOS Tier 3 PR proofs (credential-free Git bundle, digest verification, staged suite rollout, release-token exclusion) for the external verification rollout.
- Deferred a host-local `budgets.max_open_prs` cap in `foreman-coordinatord` for initial Tier 3 rollout in favor of existing repo `max_parallel` / `touches`-overlap bounds and optional single-episode external throttling.
