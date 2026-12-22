# refactor(tests): share planning and admission case tables

## What changed

Share the launch, resume and notify lane-identity matrix and invalid startup-timeout rows. Move state-only planner cases into YAML fixtures, and fold queued admission holds, ledger occupancy, invalid configuration layers, write diagnostics and diagnostic seed permission cases into tables.

## Why

Each behavior retains its decisive assertions while sharing setup, so new variants can be added without copying scripts. Process deadline and cancellation tests keep their existing synchronization and execution groups.
