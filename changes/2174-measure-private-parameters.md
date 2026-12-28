# feat(measure): persist private parameters and verify claim evidence atomically

## What changed

`foreman measure ticket` persists raw parameter file bytes under the control directory with 0700 directories and a 0600 file before inserting the ticket row, and parameter-set digests hash those raw bytes with SHA-256. `foreman measure claim` verifies the private parameter file, emits `FOREMAN_MEASURE_PARAMETERS` and `FOREMAN_MEASURE_OUTPUT` alongside the existing claim environment, and atomically rechecks the ticket, digest and candidate parameter-set freshness before spending. Live measure commands purge private evidence older than seven days, while dry runs and unpublished previews write nothing.

## Why

Consumer measurement adapters need exact raw parameter file digests, private claim evidence paths, and single-use claims that refuse tampered or changed parameter files atomically.
