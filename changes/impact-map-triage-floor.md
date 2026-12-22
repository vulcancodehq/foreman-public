# feat(verification): add Tier 3 impact map and reverse-dependency floor

## What changed

The Tier 3 triage command selects suites from changed paths and workspace reverse dependencies. Unmapped changes require the full suite catalog. Git ranges can exclude proven release version updates from the floor.

## Why

Release promotion needs a deterministic minimum suite selection for every candidate.

## Decisions

The manifest parser uses Node built-ins. Git ranges exclude verified release version updates and require all suites for non-regular entries.
