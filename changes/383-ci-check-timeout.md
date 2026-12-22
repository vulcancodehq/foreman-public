# fix(ci): give the check job enough time for the test suite

## What changed

Raised the CI `check` job timeout from 10 to 20 minutes.

## Why

The suite takes about 6–10 minutes. The 10-minute limit cancelled run 38709580420 during `pnpm test` without reporting a failing test.

## Decisions

Use 20 minutes to give about twice the longest reported successful run's duration. Raising the limit preserves the suite; optimizing it would require timing evidence that has not been gathered. The report and release job limits remain unchanged.
