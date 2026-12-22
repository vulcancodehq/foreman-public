# fix(tests): isolate real-process tests from shared suite load

## What changed

Foreman's real-process and lock-sensitive test files run one at a time after the shared suite locally. CI waits for every shared Foreman, Pair and Workflow suite before starting the same serial group. CI workflow runs queue together so files from another push or dispatch cannot overlap the serial group. Shared files retain glob discovery, and a structural check verifies that the groups cover every file exactly once and that serial files exist.

Ledger-availability checks use a gated competing writer and a controlled monotonic clock instead of a short contender deadline and fixed sleep. Transfer-budget checks explicitly advance mock timers instead of waiting for wall time.

## Why

Fixed real deadlines made unrelated changes vulnerable to CPU and filesystem contention. Controlled waits exercise deadline handling deterministically, while real child-process and kill paths retain their assertions in isolation.

## Decisions

The serial group contains attempts, run-diagnostic, lane-stdout, lane-identity and run-pr-check. Production timeouts, budgets and interfaces remain unchanged. Three consecutive full CI runs after merge remain the coordinator's responsibility.
