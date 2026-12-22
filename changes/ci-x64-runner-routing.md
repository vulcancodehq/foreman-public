# ci(release): route x86_64 release builds via CI_RUNS_ON

## What changed

Linux x86_64 release builds use `CI_RUNS_ON` with an `ubuntu-24.04` fallback. Linux ARM64 release builds use `CI_LINUX_ARM_RUNS_ON` with an `ubuntu-24.04-arm` fallback.

## Why

As `CI_RUNS_ON` moves to an x86_64 runner, each Linux release target needs a runner of its own architecture.
