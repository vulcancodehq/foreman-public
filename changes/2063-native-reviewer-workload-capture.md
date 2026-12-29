# feat(measure): align native reviewer workload capture and claim contract

## What changed

`foreman-runtime` sandbox policies gain opt-in network denial, and a capture workspace nested under a denied read path stays readable with metadata access on its ancestors. `foreman-reviewerd` snapshots performance obligations from all closing issue pages, captures declared workloads on macOS under `/usr/bin/sandbox-exec` with `deny_network`, rejects empty capture output, fails closed on Linux, persists performance records on review results, supplies bounded escaped capture data only for captured obligations in the `performance-workload-data` prompt block, and publishes exact-head workload digest markers on approved `Pair review` checks across check summary and text without splitting marker lines or trusting marker-like reviewer summary lines. The end-to-end measure test covers native review publication, ticket, claim, adapter execution, observation import, stale digest refusal and tampered parameter refusal. Documentation describes the native capture boundary.

## Why

Performance measurement claims, reviewer digests and tickets must interoperate end to end with declared consumer workloads without failing before measurement or accepting unverified digests.

## Decisions

- Native capture is restricted to macOS `sandbox-exec` with `deny_network: true` and `node` resolved without a shell from `PATH`; Linux fails closed as `capture-failed` until Bubblewrap and a seccomp BPF filter are added.
