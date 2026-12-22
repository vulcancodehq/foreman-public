# fix(supervision): add CPU pressure hysteresis and stop routine coordinator pressure wakes

## What changed

CPU pressure uses consecutive polls and separate entry and recovery thresholds. Kernel memory pressure applies immediately. Repository event subscriptions skip host pressure transitions, which remain available on the unscoped stream.

## Why

Short CPU load fluctuations during builds could repeatedly block admissions and wake every repository coordinator.

## Decisions

The default one-minute CPU load thresholds are 2.5 per core for warn and 3.5 for critical. Each boundary requires three consecutive readings to enter or recover, and recovery uses 80% of the entry threshold. Launch and resume admission use the governor's confirmed pressure, visible in `foreman capacity` and `foreman status`.
