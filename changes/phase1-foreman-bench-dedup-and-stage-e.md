# refactor(bench): share soak fixtures and move rate-limit stress coverage

## What changed

The `foreman-github` integration suite now exercises the GitHub rate-limit governor with a 30-lane, eight-scope virtual-time workload. The soak report omits the governor metrics and gate. The soak uses shared Git fixtures and Unix RPC framing, and its conflict subscription and host sampling each have a dedicated stage helper.

## Why

The rate-limit workload exercises the governor through an injected clock and runs independently of the daemon soak. Shared helpers keep the soak focused on daemon behavior.

## Decisions

Each timed RPC includes opening a fresh Unix socket and reading the response. The conflict stage waits for the disjoint PR's replayed open event before pushing to `main`. The teardown stage samples host pressure and RSS before stopping lanes.
