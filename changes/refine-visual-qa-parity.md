# fix(refine): restore visual_qa brief hydration, design scenario listing, and apply validation parity

## What changed

Refinement briefs list visual scenarios and design notes from the pinned default branch. `foreman design` reports the product's owned scenarios. `foreman refine --apply --validate-visual` checks design declarations, scenario ownership, recipe check IDs, and coverage of each required recipe.

## Why

The Rust port left briefs without the scenario evidence they need and dropped validation that catches incomplete or mismatched declarations.

## Decisions

Briefs omit the scenario list when the pinned evidence is unavailable or exceeds the traversal limits. A design note is `null` when the directory has no `NOTE.md`. For products with multiple design directories, the brief reports each directory and preserves the primary `directory` and `note` fields.
