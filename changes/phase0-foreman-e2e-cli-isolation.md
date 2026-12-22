# refactor(e2e): extract foreman-cli daemon E2E suites into foreman-e2e

## What changed

`foreman-e2e` runs the Foreman CLI end-to-end suites against the in-process daemon through a test binary that calls `foreman_cli::run()`. `foreman-cli` runs its standalone command and mock Unix-socket tests.

## Why

Separating the suites removes the daemon build from standalone `foreman-cli` tests and preserves end-to-end coverage in the workspace.
