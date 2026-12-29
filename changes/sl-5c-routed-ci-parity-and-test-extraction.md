# chore(ci): add routed-Seatbelt CI parity gate and incremental monolith test extraction

## What changed

- `ci.yml` has a `routed-parity` job. It runs path-sensitive `foremand` integration tests and the macOS E2E loopback tests with `TMPDIR` in a `routed/.test` directory. `check` fails if the job fails.
- Five tests that read through the real GitHub delta client moved unchanged from `webhooks_sync.rs` to `github_delta_reads.rs`. The helpers that both files use moved to `harness.rs`.
- `foreman-file` advises against blocking more than 8 disjoint leaves behind one Epic or a blanket chain.

## Why

Tests that passed in CI failed in lanes of the routed account, whose temporary directory contains `routed/`. Any edit to the largest `foremand` test file selected all of its tests. Blanket blockers kept independent leaves from starting.

## Decisions

- The job is skipped when no relevant path changed, so `check` accepts a skipped result and no other result except success.
- The job sets the path but applies no Seatbelt profile. The `rust` job runs the live Seatbelt tests.
- The extracted tests are a module of the existing integration target, so no second test binary is linked.
