# feat(authority): check routine delegation before AFK startup

## What changed

Add read-only `authority readiness --profile routine`, with repository and goal coverage, human and versioned JSON reports, and exact founder-terminal grant proposals. Gate initial AFK watch, launch and launch-capable recovery on fresh readiness.

## Why

Missing or insufficient grants should be visible before unattended work starts. Existing grants remain reusable, while founder terminal consent and fresh per-action checks retain their boundaries.
