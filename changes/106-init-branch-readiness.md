# fix(init): require the default-branch config for readiness

## What changed

Init checks the effective checkout config and the default-branch config when they differ, labels each readiness report, and requires both to pass before exiting 0.

## Why

A valid checkout file could previously hide an invalid or missing default-branch config from init's exit status.

## Decisions

Checkout-first planning and the final effective-config doctor report remain as specified in #102. The extra branch report uses standalone doctor's checks and shares init's refreshed snapshot.
