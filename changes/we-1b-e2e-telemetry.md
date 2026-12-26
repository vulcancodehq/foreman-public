# fix(e2e): add generation occupancy and token fields to macos-e2e telemetry rules

## What changed

The `macos-e2e` telemetry rules expect the eight occupancy, compaction and token fields of a `lane_generation` record. Each one must be present and hold a count or `null`.

## Why

#2076 added these fields to `foreman telemetry export`. The rules accept only the exact documented fields, so `macos-e2e` failed on `main`.
