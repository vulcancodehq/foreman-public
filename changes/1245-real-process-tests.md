# fix(ci): make recurring real-process test failures deterministic

## What changed

Gate diagnostic budget expiry on observed output and a running detached descendant.
Publish the stdout harness status atomically and wait for publication without a deadline.
Disable automatic git housekeeping in seed fixtures and tolerate vanished directories during cleanup.

## Why

These tests repeatedly failed under runner load or on Linux because their synchronization and cleanup raced with the processes they exercised. Deterministic seams reproduce each mechanism while retaining the existing behavior assertions and two-second stdout writing window.
