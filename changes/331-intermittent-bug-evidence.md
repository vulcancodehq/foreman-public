# feat(coordinator): require seam or bounded evidence for intermittent bugs

## What changed

Diagnostics report outcome and observation counts. Refinement, coordinator investigation and Pair handoff require a deterministic seam or declared bounded evidence for intermittent defects, repeating the trigger after repair and handing back inconclusive evidence.

## Why

An isolated passing run or zero observations within a budget cannot establish absence of an intermittent defect.
