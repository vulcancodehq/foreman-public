# refactor(foremand): split daemon services and tighten pressure admission

## What changed

Split the core, resource governor, daemon startup and runtime, and configuration into focused modules. Resolve configured lane UIDs at startup and reuse them for socket admission and capability verification. Preserve pending wake catch-up while memory pressure suppresses syncing.

## Why

Under warning pressure, Foreman can resume parked-armed lanes to finish in-flight pull requests. Exited lanes wait for normal pressure before occupying another active lane slot.

## Decisions

`snapshot_builder::build_snapshot` takes a `SnapshotInput` value. The daemon shares one scheduler for its periodic jobs and runs route-exhaustion cleanup and WAL checkpoints through maintenance.
