# fix(checks): hand recipes an empty VERIFY_RUN_DIR

## What changed

Create an empty run directory before launching a check. The synthetic recipe now creates its own state directory, and tests cover launch, missing evidence, and cleanup.

## Why

Some recipes reject a nonempty run directory as a reused attempt. Pre-creating subdirectories blocked those recipes before they could launch.

## Decisions

The runner keeps the recorded `run/evidence` path even when a recipe never creates it. Published blocked or failed results now report missing evidence instead of an empty-tree digest.
