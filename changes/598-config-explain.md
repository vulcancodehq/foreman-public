# feat(cli): share command definitions and explain effective config

## What changed

Added a typed command definition helper and migrated handover and rearm without changing their interfaces. Added the read-only config --explain command with human and JSON output for implementer, launcher, refiner and lane settings and their sources.

## Why

Shared parsing keeps commands consistent. Explaining the same resolution functions used at runtime makes configuration precedence visible without launching a lane.

## Decisions

Required checkout paths retain handover's existing realpath and origin validation. Context checkout resolution reuses the existing resolver. Standalone readHandover callers retain their origin guard, while the migrated command checks once through the framework.
