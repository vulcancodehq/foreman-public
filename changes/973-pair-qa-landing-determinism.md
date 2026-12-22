# fix(pair): make QA landing evidence tests deterministic

## What changed

Run the approved, shadow and non-UI synthetic merged cases without a landing deadline. Bound fake GitHub snapshot reads independently of machine speed and retain the 1 ms timeout-unit seam.

## Why

Subprocess startup under the package test workload could exhaust the five-second deadline before the scripted merged snapshot. QA evidence and external disarm assertions remain unchanged, as do production behavior and merge policy.
