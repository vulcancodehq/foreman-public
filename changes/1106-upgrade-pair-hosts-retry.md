# fix(upgrade): retry recoverable lane Pair host failures

## What changed

Upgrade retries recoverable lane host failures across five installer runs, waiting 5, 10, 20 and 30 seconds. Listing refusals retain a bounded, redacted stderr tail and display it behind a fixed `stderr|` prefix in the Pair hosts detail so lane output cannot imitate Foreman remedy lines. Failed upgrades direct the operator to `foreman upgrade`, naming any missing lane CLI prerequisite.

## Why

Transient lane listings could outlast the installer's per-call retries and leave the operator with manual installer commands. A longer retry window lets upgrade finish on its own while retaining the diagnostics needed to investigate persistent failures.

## Decisions

Keep per-call retries and per-host rollback. Retry only readable reports whose broken rows are recoverable lane hosts; preserve founder behaviour and the installer's low-level manual fallback.
