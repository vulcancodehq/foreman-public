# feat(design): adopt hand-filed designs under delegated authority

## What changed

Add design adoption with founder or product-scoped grant authority, generated lanes, verified trust and blocker repair. Refinement reports adoption commands for untrusted design candidates, including unlinked markers excluded from the normal plan. An adoption attempt without a write releases the next refinement attempt while lanes run. Design filing accepts stopped product lanes while retaining running and reserved lane gates.

## Why

Hand-filed designs need a safe path into launchable work without manual label changes. The new design-adoption class also lets the coordinator authorize a second design while preserving separate design PR approval.
